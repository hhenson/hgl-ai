//! The `layers` command (`cmd.checks.layers.v1`): checks each named context layer file
//! whole (`design/v3/2-architecture.md`, "The file of a layer"). Reads only the named
//! files, and for a path cited as a record asks only whether it exists in the repository.
//!
//! Rules: `layer-head`, `layer-form`, `layer-record`, `layer-line`, `layer-glossary`,
//! `layer-cap` and `layer-near-cap` (advisory).

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};
use hgl_ai_kit::command::{Ctx, Done};
use serde_json::{Value, json};

use crate::{
    change::usable,
    finding::{Finding, Report},
    options::{self, Options},
    rust_source::re,
    source::{Input, Source},
};

/// Maximum length in Unicode scalar values of an item without its record (`note.distil` `line`).
const MAX_LINE_CHARS: usize = 400;

struct Head {
    layer: String,
    cap: u64,
}

struct LayerRow {
    file: String,
    layer: String,
    tokens: u64,
    cap: u64,
}

impl LayerRow {
    fn json(&self) -> Value {
        json!({
            "file": self.file,
            "layer": self.layer,
            "tokens": self.tokens,
            "cap": self.cap,
        })
    }

    fn text(&self) -> String {
        let file = &self.file;
        let layer = &self.layer;
        let (tokens, cap) = (self.tokens, self.cap);
        format!("{file}: {layer} {tokens}/{cap} tokens")
    }
}

pub fn run(ctx: &Ctx) -> Result<Done> {
    let (options, files) = parse_args(ctx)?;
    if ctx.request.is_none()
        && let Some(root) = &options.root
        && !root.is_dir()
    {
        bail!("{}: not a directory", root.display());
    }
    let input = Input::read(ctx, &options, false)?;
    check(input.head.as_ref(), &files)?
        .only(&options.rules)
        .finish()
}

fn parse_args(ctx: &Ctx) -> Result<(Options, Vec<String>)> {
    let mut options = Options::default();
    let mut files = Vec::new();
    let mut it = options::command_args(ctx).iter().skip(1).peekable();
    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_owned())),
            _ => (arg.as_str(), None),
        };
        match flag {
            "--root" => {
                let value = inline.or_else(|| it.next().cloned());
                options.root = Some(options::root(value)?);
            }
            "--rule" => {
                let value = options::option_value(inline, &mut it);
                options.rules.push(options::rule(value)?);
            }
            _ if arg.starts_with('-') => bail!("unknown option {arg}"),
            _ => files.push(arg.clone()),
        }
    }
    if ctx.request.is_some() && (options.root.is_some() || !options.rules.is_empty()) {
        bail!("a request gives the tree: --root and --rule are not taken with it");
    }
    options::known("layers", &options.rules)?;
    if files.is_empty() {
        bail!("layers needs at least one file");
    }
    for file in &files {
        if !usable(file) {
            bail!("{file}: not a plain repository path");
        }
    }
    Ok((options, files))
}

pub fn check(source: &dyn Source, files: &[String]) -> Result<Report> {
    let mut report = Report::new("layers");
    let mut checked: u64 = 0;
    let mut rows: Vec<LayerRow> = Vec::new();
    let mut seen_layers: BTreeMap<String, String> = BTreeMap::new();

    let mut seen_files = BTreeSet::new();
    for file in files.iter().filter(|file| seen_files.insert(*file)) {
        let Some(bytes) = source.read_bytes(file)? else {
            report.push(Finding::new("layer-head", file, "file not found"));
            continue;
        };
        let text =
            std::str::from_utf8(&bytes).map_err(|_| anyhow::anyhow!("{file}: not valid UTF-8"))?;
        checked += 1;
        if let Some(row) = check_file(source, file, text, &mut seen_layers, &mut report)? {
            report.note(row.text());
            rows.push(row);
        }
    }

    report.set("checked", checked.into());
    let layers = Value::Array(rows.iter().map(LayerRow::json).collect());
    report.set("layers", layers);
    Ok(report)
}

fn check_file(
    source: &dyn Source,
    file: &str,
    text: &str,
    seen_layers: &mut BTreeMap<String, String>,
    report: &mut Report,
) -> Result<Option<LayerRow>> {
    if text.is_empty() {
        report.push(Finding::new("layer-head", file, "empty file: missing head line").at(1));
        return Ok(None);
    }

    let body = text.strip_suffix('\n').unwrap_or(text);
    let raw_lines: Vec<&str> = body.split('\n').collect();

    if let Some(idx) = raw_lines.iter().position(|l| l.contains('\r')) {
        let msg = "Windows line ends (CRLF); use LF";
        report.push(Finding::new("layer-form", file, msg).at(idx + 1));
    }

    let first = raw_lines[0].strip_suffix('\r').unwrap_or(raw_lines[0]);
    let row = match parse_head(first) {
        Ok(head) => {
            if let Some(earlier) = seen_layers.get(&head.layer) {
                if earlier != file {
                    let layer = &head.layer;
                    let msg = format!("layer `{layer}` is already named by {earlier}");
                    report.push(Finding::new("layer-head", file, msg).at(1));
                }
            } else {
                seen_layers.insert(head.layer.clone(), file.to_owned());
            }
            let tokens = (text.len() as u64).div_ceil(4);
            let cap = head.cap;
            if tokens > cap {
                let msg = format!("{tokens} tokens exceeds cap {cap}");
                report.push(Finding::new("layer-cap", file, msg));
            } else if u128::from(tokens) * 4 > u128::from(cap) * 3 {
                let msg = format!("{tokens} of {cap} tokens (over 3/4 of cap; back-test is due)");
                report.push(Finding::new("layer-near-cap", file, msg).advisory());
            }
            Some(LayerRow {
                file: file.to_owned(),
                layer: head.layer,
                tokens,
                cap,
            })
        }
        Err(why) => {
            report.push(Finding::new("layer-head", file, why).at(1));
            None
        }
    };

    let mut in_glossary = false;
    let mut in_fence: Option<(u8, usize)> = None;
    let mut glossary_terms: BTreeMap<String, usize> = BTreeMap::new();

    for (idx, raw) in raw_lines.iter().enumerate().skip(1) {
        let line_no = idx + 1;
        let line = raw.strip_suffix('\r').unwrap_or(raw);

        if let Some((ch, min_len)) = in_fence {
            if fence_close(line, ch, min_len) {
                in_fence = None;
            }
            continue;
        }

        if line.is_empty() {
            continue;
        }

        if let Some(fence) = fence_open(line) {
            in_fence = Some(fence);
            report.push(Finding::new("layer-form", file, "code block is not allowed").at(line_no));
            continue;
        }

        if let Some((level, title)) = parse_heading(line) {
            if level == 2 && title == "Glossary" {
                in_glossary = true;
            } else if level <= 2 {
                in_glossary = false;
            }
            continue;
        }

        if let Some(item) = line.strip_prefix("- ") {
            if item.trim().is_empty() {
                report.push(Finding::new("layer-form", file, "empty list item").at(line_no));
                continue;
            }
            if nested_block(item) {
                let msg = "nested block syntax in list item is not allowed";
                report.push(Finding::new("layer-form", file, msg).at(line_no));
                continue;
            }
            if in_glossary {
                check_glossary_item(source, file, line_no, item, &mut glossary_terms, report)?;
            } else {
                check_record_item(source, file, line_no, item, report)?;
            }
            continue;
        }

        let why = if line.starts_with([' ', '\t']) {
            let trimmed = line.trim_start_matches([' ', '\t']);
            if trimmed.is_empty() {
                "blank line with whitespace"
            } else if trimmed.starts_with("- ") {
                "indented list item is not allowed"
            } else {
                "indented or continued line is not allowed"
            }
        } else if line.starts_with('|') {
            "table is not allowed"
        } else {
            "only headings, single-line list items and blank lines are allowed"
        };
        report.push(Finding::new("layer-form", file, why).at(line_no));
    }

    Ok(row)
}

fn valid_repo(repo: &str) -> bool {
    re!(r"^[A-Za-z0-9_-][A-Za-z0-9._-]{0,99}$").is_match(repo)
}

fn valid_role(role: &str) -> bool {
    re!(r"^[a-z][a-z-]{0,31}$").is_match(role)
}

fn valid_layer(layer: &str) -> bool {
    if layer == "core" {
        return true;
    }
    if let Some(repo) = layer.strip_prefix("project ") {
        return valid_repo(repo);
    }
    if let Some(role) = layer.strip_prefix("role ") {
        return valid_role(role);
    }
    false
}

fn parse_head(line: &str) -> std::result::Result<Head, String> {
    let Some(inner) = line
        .strip_prefix("<!-- hgl-ai:layer ")
        .and_then(|rest| rest.strip_suffix(" -->"))
    else {
        return Err("first line must be `<!-- hgl-ai:layer LAYER; cap N; keeper ROLE -->`".into());
    };
    let parts: Vec<&str> = inner.split("; ").collect();
    let [layer, cap_part, keeper_part] = parts[..] else {
        return Err("head line must have `LAYER; cap N; keeper ROLE` separated by `; `".into());
    };
    if !valid_layer(layer) {
        return Err(format!(
            "invalid layer `{layer}`: expected `core`, `project REPO` or `role ROLE`"
        ));
    }
    let Some(cap_str) = cap_part.strip_prefix("cap ") else {
        return Err(format!("expected `cap N`, found `{cap_part}`"));
    };
    if !re!(r"^[0-9]+$").is_match(cap_str) {
        return Err(format!(
            "invalid cap `{cap_str}`: expected a whole number above 0"
        ));
    }
    let cap: u64 = cap_str
        .parse()
        .map_err(|_| format!("invalid cap `{cap_str}`: out of range"))?;
    if cap == 0 {
        return Err(format!(
            "invalid cap `{cap_str}`: expected a whole number above 0"
        ));
    }
    let Some(keeper) = keeper_part.strip_prefix("keeper ") else {
        return Err(format!("expected `keeper ROLE`, found `{keeper_part}`"));
    };
    if !valid_role(keeper) {
        return Err(format!("invalid keeper `{keeper}`: expected a role name"));
    }
    Ok(Head {
        layer: layer.to_owned(),
        cap,
    })
}

pub(crate) fn parse_heading(line: &str) -> Option<(usize, &str)> {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = line[hashes..].strip_prefix(' ')?;
    let title = rest.trim();
    if title.is_empty() {
        return None;
    }
    Some((hashes, title))
}

pub(crate) fn fence_open(line: &str) -> Option<(u8, usize)> {
    let trimmed = line.trim_start_matches([' ', '\t']);
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let len = trimmed.bytes().take_while(|&b| b == first).count();
    if len < 3 {
        return None;
    }
    if first == b'`' && trimmed[len..].contains('`') {
        return None;
    }
    Some((first, len))
}

pub(crate) fn fence_close(line: &str, ch: u8, min_len: usize) -> bool {
    let trimmed = line.trim_start_matches([' ', '\t']);
    let len = trimmed.bytes().take_while(|&b| b == ch).count();
    len >= min_len && trimmed[len..].trim().is_empty()
}

fn nested_block(item: &str) -> bool {
    if item.starts_with('\t') || item.starts_with("    ") {
        return true;
    }
    let rest = item.trim_start_matches(' ');
    if rest.starts_with('>') || fence_open(rest).is_some() || is_thematic_break(rest) {
        return true;
    }
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) && matches!(rest.as_bytes().get(hashes), None | Some(b' ' | b'\t'))
    {
        return true;
    }
    if matches!(rest.as_bytes().first(), Some(b'-' | b'*' | b'+'))
        && matches!(rest.as_bytes().get(1), None | Some(b' ' | b'\t'))
    {
        return true;
    }
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    (1..=9).contains(&digits)
        && matches!(rest.as_bytes().get(digits), Some(b'.' | b')'))
        && matches!(rest.as_bytes().get(digits + 1), None | Some(b' ' | b'\t'))
}

fn is_thematic_break(line: &str) -> bool {
    let mut marker = None;
    let mut count = 0usize;
    for b in line.bytes() {
        match b {
            b' ' | b'\t' => {}
            b'-' | b'*' | b'_' => {
                if let Some(m) = marker {
                    if m != b {
                        return false;
                    }
                } else {
                    marker = Some(b);
                }
                count += 1;
            }
            _ => return false,
        }
    }
    count >= 3
}

fn valid_rule_id(record: &str) -> bool {
    re!(r"^[A-Z]{2,}-[1-9][0-9]*[a-z]?$").is_match(record)
}

fn valid_issue(record: &str) -> bool {
    let Some((repo, num)) = record.split_once('#') else {
        return false;
    };
    valid_repo(repo) && re!(r"^[1-9][0-9]*$").is_match(num)
}

fn split_record(item: &str) -> Option<(&str, &str)> {
    let without_close = item.trim_end().strip_suffix(']')?;
    let open = without_close.rfind('[')?;
    let inside = &without_close[open + 1..];
    if inside.contains(']') {
        return None;
    }
    let body = without_close[..open].strip_suffix(' ')?;
    Some((body, inside))
}

fn is_record_list(source: &dyn Source, inside: &str) -> Result<bool> {
    let mut any = false;
    for part in inside.split(',') {
        let record = part.trim();
        if record.is_empty() {
            return Ok(false);
        }
        if !(valid_rule_id(record) || valid_issue(record) || source.exists(record)?) {
            return Ok(false);
        }
        any = true;
    }
    Ok(any)
}

fn check_record_item(
    source: &dyn Source,
    file: &str,
    line_no: usize,
    item: &str,
    report: &mut Report,
) -> Result<()> {
    let (body, records) = match split_record(item) {
        Some((body, records)) => (body, Some(records)),
        None => (item, None),
    };
    if body.trim().is_empty() {
        report.push(Finding::new("layer-form", file, "list item has no text").at(line_no));
    } else {
        let chars = body.chars().count();
        if chars > MAX_LINE_CHARS {
            let msg = format!("item is {chars} characters, over the {MAX_LINE_CHARS} limit");
            report.push(Finding::new("layer-line", file, msg).at(line_no));
        }
    }
    let Some(records) = records else {
        let msg = "item must end with one or more records in brackets";
        report.push(Finding::new("layer-record", file, msg).at(line_no));
        return Ok(());
    };
    if records.trim().is_empty() {
        let msg = "empty record list in brackets";
        report.push(Finding::new("layer-record", file, msg).at(line_no));
        return Ok(());
    }
    for part in records.split(',') {
        let record = part.trim();
        if record.is_empty() {
            let msg = "empty record in brackets";
            report.push(Finding::new("layer-record", file, msg).at(line_no));
            continue;
        }
        if valid_rule_id(record) || valid_issue(record) || source.exists(record)? {
            continue;
        }
        let msg = format!("record `{record}` is not a rule id, issue, or existing repository path");
        report.push(Finding::new("layer-record", file, msg).at(line_no));
    }
    Ok(())
}

/// Unicode default case folding (C + F): leaves U+0131 (`ı`) unchanged per
/// `CaseFolding.txt` (Turkic `T` mappings are separate), and folds every other character
/// via `char` lower -> upper -> lower so case-equivalent forms (`Σ`/`σ`/`ς`, `ß`/`ẞ`/`ss`)
/// share the same key.
fn case_fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c == '\u{0131}' {
            out.push(c);
        } else {
            for lo in c.to_lowercase() {
                for up in lo.to_uppercase() {
                    out.extend(up.to_lowercase());
                }
            }
        }
    }
    out
}

fn check_glossary_item(
    source: &dyn Source,
    file: &str,
    line_no: usize,
    item: &str,
    terms: &mut BTreeMap<String, usize>,
    report: &mut Report,
) -> Result<()> {
    let chars = item.chars().count();
    if chars > MAX_LINE_CHARS {
        let msg = format!("item is {chars} characters, over the {MAX_LINE_CHARS} limit");
        report.push(Finding::new("layer-line", file, msg).at(line_no));
    }
    if let Some((_, inside)) = split_record(item)
        && is_record_list(source, inside)?
    {
        let msg = "glossary item must not have a record";
        report.push(Finding::new("layer-glossary", file, msg).at(line_no));
    }
    let Some((term, meaning)) = item.split_once(": ") else {
        let msg = "glossary item must be `Term: meaning`";
        report.push(Finding::new("layer-glossary", file, msg).at(line_no));
        return Ok(());
    };
    let term = term.trim();
    if term.is_empty() || meaning.trim().is_empty() {
        let msg = "glossary item must be `Term: meaning`";
        report.push(Finding::new("layer-glossary", file, msg).at(line_no));
        return Ok(());
    }
    let key = case_fold(term);
    if let Some(first) = terms.get(&key) {
        let msg = format!("glossary term `{term}` already defined on line {first}");
        report.push(Finding::new("layer-glossary", file, msg).at(line_no));
    } else {
        terms.insert(key, line_no);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::Mem;
    use hgl_ai_kit::command::{EXIT_FAIL, EXIT_NOT_READY, EXIT_USAGE, WithValue, exit_code_for};

    const SPEC_EXAMPLE: &str = "\
<!-- hgl-ai:layer core; cap 6000; keeper architect -->
# Core

- Search the earlier rulings before you ask the owner. [WRK-1]
- A unit test uses virtual time and starts no process. [WRK-12, hgl-ai#305]
- How a batch is landed by hand. [docs/roles.md]

## Glossary

- Ready: the author's statement that a head passes its checks.
";

    fn run_mem(tree: &[(&str, &str)], files: &[&str]) -> Result<Done> {
        let mem = Mem::new(tree.iter().copied());
        let files: Vec<String> = files.iter().map(|s| (*s).to_owned()).collect();
        check(&mem, &files)?.finish()
    }

    fn rules_of(err: &anyhow::Error) -> Vec<String> {
        let value = &err.downcast_ref::<WithValue>().unwrap().value;
        value["rules"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn spec_example_passes_and_prints_tokens_and_cap() {
        let done = run_mem(
            &[
                ("context/core.md", SPEC_EXAMPLE),
                ("docs/roles.md", "# Roles\n"),
            ],
            &["context/core.md"],
        )
        .unwrap();
        let expected_tokens = (SPEC_EXAMPLE.len() as u64).div_ceil(4);
        assert_eq!(done.value["checked"], json!(1));
        assert_eq!(done.value["rules"], json!([]));
        assert_eq!(
            done.value["layers"],
            json!([{
                "file": "context/core.md",
                "layer": "core",
                "tokens": expected_tokens,
                "cap": 6000
            }])
        );
        let summary = format!("context/core.md: core {expected_tokens}/6000 tokens");
        assert!(done.text.contains(&summary), "{}", done.text);
        assert!(done.text.ends_with("layers: pass"), "{}", done.text);
    }

    #[test]
    fn layer_head_refuses_missing_file_bad_head_and_duplicate_layer() {
        let err = run_mem(&[], &["context/missing.md"]).unwrap_err();
        assert_eq!(exit_code_for(&err), EXIT_NOT_READY);
        assert_eq!(rules_of(&err), ["layer-head"]);
        let value = &err.downcast_ref::<WithValue>().unwrap().value;
        assert_eq!(value["checked"], json!(0));
        assert_eq!(value["layers"], json!([]));

        for bad in [
            "",
            "# Core\n- Item. [WRK-1]\n",
            "<!-- hgl-ai:layer unknown; cap 100; keeper architect -->\n",
            "<!-- hgl-ai:layer project .bad; cap 100; keeper architect -->\n",
            "<!-- hgl-ai:layer role BadRole; cap 100; keeper architect -->\n",
            "<!-- hgl-ai:layer core; cap 0; keeper architect -->\n",
            "<!-- hgl-ai:layer core; cap 00; keeper architect -->\n",
            "<!-- hgl-ai:layer core; cap -5; keeper architect -->\n",
            "<!-- hgl-ai:layer core; cap 100; keeper Bad -->\n",
            "<!-- hgl-ai:layer core; cap 100 -->\n",
        ] {
            let err = run_mem(&[("a.md", bad)], &["a.md"]).unwrap_err();
            assert_eq!(exit_code_for(&err), EXIT_NOT_READY, "{bad:?}");
            assert_eq!(rules_of(&err), ["layer-head"], "{bad:?}");
        }

        // Leading zeros in a positive cap are accepted.
        let padded = "<!-- hgl-ai:layer core; cap 0600; keeper architect -->\n- Rule. [WRK-1]\n";
        let done = run_mem(&[("a.md", padded)], &["a.md"]).unwrap();
        assert_eq!(done.value["layers"][0]["cap"], json!(600));

        // Valid project and role heads pass; naming the same file twice is not a duplicate.
        let proj =
            "<!-- hgl-ai:layer project hgl-ai; cap 200; keeper architect -->\n- Rule. [WRK-1]\n";
        let role =
            "<!-- hgl-ai:layer role reviewer; cap 200; keeper designer -->\n- Rule. [GEN-5d]\n";
        assert!(run_mem(&[("a.md", proj), ("b.md", role)], &["a.md", "b.md"]).is_ok());
        assert!(run_mem(&[("a.md", proj)], &["a.md", "a.md"]).is_ok());

        // Two distinct files naming the same layer are refused.
        let err = run_mem(&[("a.md", proj), ("b.md", proj)], &["a.md", "b.md"]).unwrap_err();
        assert_eq!(exit_code_for(&err), EXIT_NOT_READY);
        assert_eq!(rules_of(&err), ["layer-head"]);
        let value = &err.downcast_ref::<WithValue>().unwrap().value;
        assert_eq!(value["files"], json!(["b.md"]));
        assert_eq!(value["layers"].as_array().unwrap().len(), 2);

        // Git metadata paths in a request tree are not readable as layers.
        let err = run_mem(&[(".git/HEAD", proj)], &[".git/HEAD"]).unwrap_err();
        assert_eq!(exit_code_for(&err), EXIT_NOT_READY);
        assert_eq!(rules_of(&err), ["layer-head"]);
    }

    #[test]
    fn layer_form_refuses_prose_tables_code_blocks_multiline_and_indented_items() {
        let head = "<!-- hgl-ai:layer core; cap 500; keeper architect -->\n# Core\n\n";
        let check_form = |name: &str, body: &str| {
            let text = format!("{head}{body}");
            let err = run_mem(&[("a.md", &text)], &["a.md"]).unwrap_err();
            assert_eq!(exit_code_for(&err), EXIT_NOT_READY, "{name}");
            assert_eq!(rules_of(&err), ["layer-form"], "{name}");
        };
        check_form("paragraph", "This is a paragraph.\n");
        check_form("table", "| A | B |\n| --- | --- |\n| 1 | 2 |\n");
        check_form(
            "code block",
            "```markdown\n# Not a heading\n- Not a record\n```\n",
        );
        check_form("tilde code block", "~~~\n- Also ignored inside\n~~~\n");
        check_form(
            "multiline item",
            "- First line. [WRK-1]\n  continued line\n",
        );
        check_form("indented item", "  - Indented. [WRK-1]\n");
        check_form("tab indented", "\t- Indented. [WRK-1]\n");
        check_form("empty item", "- \n");
        check_form("thematic break", "---\n");
        check_form(
            "second head line",
            "<!-- hgl-ai:layer core; cap 500; keeper architect -->\n",
        );
        check_form("nested bullet -", "- - Nested. [WRK-1]\n");
        check_form("nested bullet *", "- * Nested. [WRK-1]\n");
        check_form("nested bullet +", "- + Nested. [WRK-1]\n");
        check_form("nested ordered", "- 1. Nested. [WRK-1]\n");
        check_form("nested heading", "- # Title [WRK-1]\n");
        check_form("nested quote", "- > Quote. [WRK-1]\n");
        check_form("nested fence", "- ```rust\n");
        check_form("nested indented code", "-     indented. [WRK-1]\n");
        check_form("nested thematic break", "- ---\n");

        // Ordinary items that start with inline punctuation still pass.
        let ok = format!(
            "{head}\
- 400 chars max. [WRK-1]
- *Bold* note. [WRK-1]
- -O2 flag. [WRK-1]
- #5107 tracked. [WRK-1]
- 1.5 seconds. [WRK-1]
"
        );
        assert!(run_mem(&[("a.md", &ok)], &["a.md"]).is_ok());
    }

    #[test]
    fn windows_line_ends_are_refused_and_the_finding_says_so() {
        let crlf = SPEC_EXAMPLE.replace('\n', "\r\n");
        let err = run_mem(
            &[("context/core.md", &crlf), ("docs/roles.md", "# Roles\n")],
            &["context/core.md"],
        )
        .unwrap_err();
        assert_eq!(exit_code_for(&err), EXIT_NOT_READY);
        assert_eq!(rules_of(&err), ["layer-form"]);
        let w = err.downcast_ref::<WithValue>().unwrap();
        let message = w.value["findings"][0]["message"].as_str().unwrap();
        assert!(
            message.contains("Windows line ends"),
            "expected Windows line ends in finding: {message}"
        );
        assert_eq!(w.value["findings"][0]["line"], json!(1));
        assert_eq!(w.value["layers"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn layer_record_checks_rule_ids_issues_and_existing_paths() {
        let head = "<!-- hgl-ai:layer core; cap 500; keeper architect -->\n# Core\n\n";
        let good = format!(
            "{head}\
- Rule id. [WRK-12]
- Sub rule id. [GEN-5d]
- Issue. [hgl-ai#305]
- Existing path. [docs/roles.md]
- Existing dir. [docs]
- Multiple. [WRK-1, hgl-ai#305, docs/roles.md]
- Brackets [a, b] in text. [WRK-2]
- Trailing spaces after record. [WRK-3]  
"
        );
        let tree = [("a.md", good.as_str()), ("docs/roles.md", "# Roles\n")];
        assert!(run_mem(&tree, &["a.md"]).is_ok());

        for bad_line in [
            "- Missing record.",
            "- Record in middle [WRK-1] then text.",
            "- Empty brackets. []",
            "- Trailing comma. [WRK-1, ]",
            "- Bad rule id zero. [WRK-0]",
            "- Lowercase rule id. [wrk-1]",
            "- Bare issue. [#305]",
            "- Zero issue. [hgl-ai#0]",
            "- Missing path. [docs/missing.md]",
            "- Escaping path. [../README.md]",
            "- Second record missing. [WRK-1, docs/missing.md]",
            "- No space before bracket.[WRK-1]",
        ] {
            let text = format!("{head}{bad_line}\n");
            let tree = [("a.md", text.as_str()), ("docs/roles.md", "# Roles\n")];
            let err = run_mem(&tree, &["a.md"]).unwrap_err();
            assert_eq!(exit_code_for(&err), EXIT_NOT_READY, "{bad_line}");
            assert_eq!(rules_of(&err), ["layer-record"], "{bad_line}");
        }
    }

    #[test]
    fn layer_line_counts_unicode_characters_without_record() {
        let head = "<!-- hgl-ai:layer core; cap 1000; keeper architect -->\n# Core\n\n";
        // Multi-byte UTF-8 letters: 'é' is 2 bytes, '—' is 3 bytes.
        let body_400 = format!("{}{}", "é".repeat(200), "—".repeat(200));
        assert_eq!(body_400.chars().count(), 400);
        assert!(body_400.len() > 400);
        let at_limit = format!("{head}- {body_400} [WRK-12, hgl-ai#305]\n");
        assert!(run_mem(&[("a.md", &at_limit)], &["a.md"]).is_ok());

        let body_401 = format!("{body_400}é");
        assert_eq!(body_401.chars().count(), 401);
        let over_limit = format!("{head}- {body_401} [WRK-1]\n");
        let err = run_mem(&[("a.md", &over_limit)], &["a.md"]).unwrap_err();
        assert_eq!(exit_code_for(&err), EXIT_NOT_READY);
        assert_eq!(rules_of(&err), ["layer-line"]);
        let value = &err.downcast_ref::<WithValue>().unwrap().value;
        assert_eq!(value["findings"][0]["line"], json!(4));

        // Extra spaces before `[record]` count as part of the item text (only one space separates).
        let extra_space = format!("{head}- {body_400}  [WRK-1]\n");
        let err = run_mem(&[("a.md", &extra_space)], &["a.md"]).unwrap_err();
        assert_eq!(exit_code_for(&err), EXIT_NOT_READY);
        assert_eq!(rules_of(&err), ["layer-line"]);
    }

    #[test]
    fn layer_glossary_checks_form_and_case_insensitive_duplicates() {
        let head = "<!-- hgl-ai:layer core; cap 500; keeper architect -->\n# Core\n\n";
        let ok = format!(
            "{head}## Glossary\n\n\
- Ready: the author's statement that a head passes its checks.\n\
- Gate: the checks a change must pass.\n\
- Range: the inclusive range [0, 1]\n\
- i: Latin small letter i.\n\
- ı: Latin small letter dotless i.\n\n\
## Rules\n\n\
- Outside glossary needs a record. [WRK-1]\n"
        );
        assert!(run_mem(&[("a.md", &ok)], &["a.md"]).is_ok());

        for bad_item in [
            "- Not a definition",
            "- MissingSpace:meaning",
            "- EmptyMeaning: ",
            "- : missing term",
            "- Ready: a passed head. [WRK-1]",
            "- Ready: a passed head. [WRK-1] ",
            "- Ready: a passed head. [hgl-ai#305]",
            "- Ready: a passed head. [docs/roles.md]",
        ] {
            let text = format!("{head}## Glossary\n\n{bad_item}\n");
            let tree = [("a.md", text.as_str()), ("docs/roles.md", "# Roles\n")];
            let err = run_mem(&tree, &["a.md"]).unwrap_err();
            assert_eq!(exit_code_for(&err), EXIT_NOT_READY, "{bad_item}");
            assert_eq!(rules_of(&err), ["layer-glossary"], "{bad_item}");
        }

        // Duplicate terms in different case, including Unicode case-equivalent forms.
        for dup in [
            "- Ready: first meaning.\n- rEaDy: second meaning.\n",
            "- Σ: first.\n- ς: second.\n",
            "- ß: first.\n- SS: second.\n",
        ] {
            let text = format!("{head}## Glossary\n\n{dup}");
            let err = run_mem(&[("a.md", &text)], &["a.md"]).unwrap_err();
            assert_eq!(exit_code_for(&err), EXIT_NOT_READY, "{dup}");
            assert_eq!(rules_of(&err), ["layer-glossary"], "{dup}");
            let value = &err.downcast_ref::<WithValue>().unwrap().value;
            assert_eq!(value["findings"][0]["line"], json!(7), "{dup}");
        }

        // Leaving glossary re-enables record requirement.
        let after = format!("{head}## Glossary\n\n- Ready: ok.\n\n## After\n\n- Missing record.\n");
        let err = run_mem(&[("a.md", &after)], &["a.md"]).unwrap_err();
        assert_eq!(rules_of(&err), ["layer-record"]);
    }

    #[test]
    fn layer_cap_and_near_cap_boundaries() {
        // Construct a file of an exact byte length with a given cap.
        let make = |cap: u64, target_bytes: usize| {
            let prefix = format!("<!-- hgl-ai:layer core; cap {cap}; keeper architect -->\n- ");
            let suffix = " [WRK-1]\n";
            let fill = target_bytes - prefix.len() - suffix.len();
            let text = format!("{prefix}{}{suffix}", "a".repeat(fill));
            assert_eq!(text.len(), target_bytes);
            text
        };

        // cap = 100 tokens -> 400 bytes exact; 3/4 of cap = 75 tokens = 300 bytes.
        // Exactly 75 tokens: clean pass, no advisory.
        let at_three_quarters = make(100, 300);
        let done = run_mem(&[("a.md", &at_three_quarters)], &["a.md"]).unwrap();
        assert_eq!(done.value["rules"], json!([]));
        assert_eq!(done.value["layers"][0]["tokens"], json!(75));

        // 76 tokens (301 bytes, rounded up to 76): advisory layer-near-cap, exits 0.
        let over_three_quarters = make(100, 301);
        let done = run_mem(&[("a.md", &over_three_quarters)], &["a.md"]).unwrap();
        assert_eq!(done.value["rules"], json!(["layer-near-cap"]));
        assert_eq!(done.value["findings"][0]["advisory"], json!(true));
        assert_eq!(done.value["layers"][0]["tokens"], json!(76));

        // Exactly at cap (400 bytes = 100 tokens): advisory layer-near-cap, NO layer-cap, exits 0.
        let at_cap = make(100, 400);
        let done = run_mem(&[("a.md", &at_cap)], &["a.md"]).unwrap();
        assert_eq!(done.value["rules"], json!(["layer-near-cap"]));
        assert_eq!(done.value["findings"][0]["advisory"], json!(true));
        assert_eq!(done.value["layers"][0]["tokens"], json!(100));

        // One token over cap (401 bytes -> 101 tokens): layer-cap, NO layer-near-cap, exits 3.
        let over_cap = make(100, 401);
        let err = run_mem(&[("a.md", &over_cap)], &["a.md"]).unwrap_err();
        assert_eq!(exit_code_for(&err), EXIT_NOT_READY);
        assert_eq!(rules_of(&err), ["layer-cap"]);
        let value = &err.downcast_ref::<WithValue>().unwrap().value;
        assert_eq!(value["layers"][0]["tokens"], json!(101));
    }

    #[test]
    fn argument_parsing_and_group_forms() {
        let req = json!({
            "tree": {
                "context/core.md": SPEC_EXAMPLE,
                "docs/roles.md": "# Roles\n"
            }
        });
        let direct = Ctx {
            args: vec!["layers".into(), "context/core.md".into()],
            request: Some(req.clone()),
            ..Ctx::default()
        };
        let grouped = Ctx {
            args: vec!["checks".into(), "layers".into(), "context/core.md".into()],
            request: Some(req.clone()),
            ..Ctx::default()
        };
        assert_eq!(run(&direct).unwrap(), run(&grouped).unwrap());

        let bad = |args: &[&str], with_req: bool, needle: &str| {
            let ctx = Ctx {
                args: args.iter().map(|s| (*s).to_owned()).collect(),
                request: with_req.then(|| req.clone()),
                ..Ctx::default()
            };
            let err = run(&ctx).unwrap_err();
            assert_eq!(exit_code_for(&err), EXIT_FAIL, "{args:?}: {err:#}");
            assert!(err.to_string().contains(needle), "{args:?}: {err:#}");
        };
        bad(&["layers"], true, "needs at least one file");
        bad(&["checks", "layers"], true, "needs at least one file");
        bad(
            &["layers", "--root", "dir", "a.md"],
            true,
            "a request gives the tree",
        );
        bad(
            &["layers", "--rule=layer-cap", "a.md"],
            true,
            "a request gives the tree",
        );
        bad(
            &["layers", "--base", "main", "a.md"],
            false,
            "unknown option --base",
        );
        bad(&["layers", "--root"], false, "--root needs a value");
        bad(
            &["layers", "../escape.md"],
            true,
            "not a plain repository path",
        );
        bad(&["layers", ""], true, "not a plain repository path");
    }

    #[test]
    fn rule_options_stand_beside_the_files() {
        let ctx = |args: &[&str]| Ctx {
            args: args.iter().map(|s| (*s).to_owned()).collect(),
            ..Ctx::default()
        };
        let (options, files) = parse_args(&ctx(&[
            "layers",
            "--rule",
            "layer-cap",
            "a.md",
            "--rule=layer-line",
            "b.md",
        ]))
        .unwrap();
        assert_eq!(options.rules, ["layer-cap", "layer-line"]);
        assert_eq!(files, ["a.md", "b.md"]);

        for args in [
            &["layers", "a.md", "--rule"][..],
            &["layers", "--rule=", "a.md"][..],
            &["layers", "--rule", "recipe", "a.md"][..],
        ] {
            let err = parse_args(&ctx(args)).unwrap_err();
            assert_eq!(exit_code_for(&err), EXIT_USAGE, "{args:?}: {err:#}");
        }
    }
}
