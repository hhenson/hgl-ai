//! Packed runners may opt in through the step's HGL_AI_RETRY_PROGRAMS=1.
//! The runner emits its selection before starting any programs and reports
//! each completed program. Child output escapes the reserved record prefixes.
//! On retry the runner receives the original command
//! with HGL_AI_RETRY_PROGRAM_IDS set to a JSON array of program identifiers.
use std::collections::{BTreeMap, BTreeSet};

pub(super) const IDS: &str = "HGL_AI_RETRY_PROGRAM_IDS";

pub(crate) const MODE: &str = "HGL_AI_RETRY_PROGRAMS";
const PLAN: &[u8] = b"hgl-test-programs-plan ";
const RESULT: &[u8] = b"hgl-test-program ";
const END: &[u8] = b"hgl-test-programs-complete ";

pub(super) fn report(log: &[u8]) -> Option<BTreeMap<String, bool>> {
    let mut lines = log.strip_suffix(b"\n")?.split(|&byte| byte == b'\n');
    let plan: Vec<String> = serde_json::from_slice(lines.next()?.strip_prefix(PLAN)?).ok()?;
    let expected: BTreeSet<_> = plan.iter().map(String::as_str).collect();
    if expected.is_empty() || expected.len() != plan.len() {
        return None;
    }
    let end = lines.next_back()?.strip_prefix(END)?;
    let count = std::str::from_utf8(end)
        .ok()?
        .trim_end_matches('\r')
        .parse::<usize>()
        .ok()?;
    if count != expected.len() {
        return None;
    }
    let mut results = BTreeMap::new();
    for line in lines {
        if line.starts_with(PLAN) || line.starts_with(END) {
            return None;
        }
        let Some(result) = line.strip_prefix(RESULT) else {
            continue;
        };
        let (id, passed): (String, bool) = serde_json::from_slice(result).ok()?;
        if id.len() > 128
            || id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_:.-".contains(&b))
            || !expected.contains(id.as_str())
            || results.insert(id, passed).is_some()
        {
            return None;
        }
    }
    (results.len() == expected.len()).then_some(results)
}

pub(super) fn failures(log: &[u8]) -> Option<BTreeSet<String>> {
    let failed: BTreeSet<_> = report(log)?
        .into_iter()
        .filter_map(|(id, passed)| (!passed).then_some(id))
        .collect();
    (!failed.is_empty()).then_some(failed)
}

pub(super) fn covers(log: &[u8], expected: &BTreeSet<String>) -> bool {
    report(log).is_some_and(|results| {
        results.len() == expected.len()
            && results
                .into_iter()
                .all(|(id, passed)| passed && expected.contains(&id))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passing_retry_covers_every_failed_program() {
        let first = b"hgl-test-programs-plan [\"core:lists\",\"sdk:length\",\"sdk:other\"]\n\
                      non-UTF-8 child output: \xff\n\
                       > hgl-test-program [\"sdk:other\",false]\n\
                      hgl-test-program [\"core:lists\",false]\n\
                      hgl-test-program [\"sdk:length\",false]\n\
                      hgl-test-program [\"sdk:other\",true]\n\
                      hgl-test-programs-complete 3\n";
        let failed = failures(first).unwrap();
        assert_eq!(
            failed,
            BTreeSet::from(["core:lists".to_owned(), "sdk:length".to_owned()])
        );
        let both = b"hgl-test-programs-plan [\"core:lists\",\"sdk:length\"]\n\
                     hgl-test-program [\"core:lists\",true]\n\
                     hgl-test-program [\"sdk:length\",true]\n\
                     hgl-test-programs-complete 2\n";
        assert!(covers(both, &failed));
        let missing = b"hgl-test-programs-plan [\"core:lists\"]\n\
                        hgl-test-program [\"core:lists\",true]\nhgl-test-programs-complete 1\n";
        assert!(!covers(missing, &failed));
        let second_failure = b"hgl-test-programs-plan [\"core:lists\",\"sdk:length\"]\n\
                               hgl-test-program [\"core:lists\",true]\n\
                               hgl-test-program [\"sdk:length\",false]\n\
                               hgl-test-programs-complete 2\n";
        assert!(!covers(second_failure, &failed));
        assert!(failures(&first[..first.len() - 1]).is_none());
    }

    #[test]
    fn rejects_ambiguous_or_incomplete_reports() {
        for log in [
            "hgl-test-programs-plan [\"suite\",\"missing\"]\nhgl-test-program [\"suite\",false]\nhgl-test-programs-complete 1\n",
            "hgl-test-programs-plan [\"suite\"]\nhgl-test-program [\"other\",false]\nhgl-test-programs-complete 1\n",
            "hgl-test-programs-plan [\"suite\"]\nhgl-test-program [\"suite\",false]\nhgl-test-program [\"suite\",true]\nhgl-test-programs-complete 1\n",
            "hgl-test-programs-plan [\"suite && other\"]\nhgl-test-program [\"suite && other\",false]\nhgl-test-programs-complete 1\n",
        ] {
            assert!(failures(log.as_bytes()).is_none());
        }
    }
}
