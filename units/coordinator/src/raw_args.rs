use anyhow::{Error, Result};
use hgl_ai_kit::command::Usage;

pub(super) fn check(
    args: &[String],
    verb: &str,
    usage_text: &str,
    reject_trailing_words: bool,
) -> Result<bool> {
    let mut words: Vec<&str> = Vec::new();
    let mut json_count = 0usize;
    let mut host_file_count = 0usize;
    let mut missing_host_file = false;
    let mut has_request = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (arg.as_str(), None),
        };
        match flag {
            "--json" if inline.is_none() => json_count += 1,
            "--host-file" => {
                host_file_count += 1;
                if inline.is_none() && it.next().is_none() {
                    missing_host_file = true;
                }
            }
            "--request" => {
                has_request = true;
                if inline.is_none() {
                    let _ = it.next();
                }
            }
            _ => words.push(arg.as_str()),
        }
    }
    let rest = match words.as_slice() {
        ["coordinator", command, rest @ ..] | [command, rest @ ..] if *command == verb => rest,
        _ => return Ok(false),
    };
    let usage = |why: &str| Error::from(Usage(format!("{why}; {usage_text}")));
    if has_request {
        return Err(usage("no request file is taken"));
    }
    if json_count > 1 {
        return Err(usage("--json is given twice"));
    }
    if host_file_count > 1 {
        return Err(usage("--host-file is given twice"));
    }
    if missing_host_file {
        return Err(usage("--host-file needs a file"));
    }
    if reject_trailing_words {
        if let Some(arg) = rest.first() {
            return Err(usage(&format!("unexpected argument {arg:?}")));
        }
    }
    Ok(true)
}
