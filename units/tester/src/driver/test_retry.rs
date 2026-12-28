//! Packed runners may opt in through the step's HGL_AI_RETRY_PROGRAMS=1.
//! They emit one result per completed program and a final count after the
//! whole selection finishes. On retry they receive the original command
//! with HGL_AI_RETRY_PROGRAM_IDS set to a JSON array of program identifiers.
use std::collections::{BTreeMap, BTreeSet};

pub(super) const MODE: &str = "HGL_AI_RETRY_PROGRAMS";
pub(super) const IDS: &str = "HGL_AI_RETRY_PROGRAM_IDS";

const RESULT: &str = "hgl-test-program ";
const END: &str = "hgl-test-programs-complete ";

pub(super) fn report(log: &[u8]) -> Option<BTreeMap<String, bool>> {
    let log = std::str::from_utf8(log).ok()?.strip_suffix('\n')?;
    let (body, end) = log.rsplit_once('\n')?;
    let count = end
        .trim_end_matches('\r')
        .strip_prefix(END)?
        .parse::<usize>()
        .ok()?;
    let mut results = BTreeMap::new();
    for line in body.lines() {
        if line.starts_with(END) {
            return None;
        }
        let Some(result) = line.strip_prefix(RESULT) else {
            continue;
        };
        let (id, passed): (String, bool) = serde_json::from_str(result).ok()?;
        if id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_:.-".contains(&b))
            || results.insert(id, passed).is_some()
        {
            return None;
        }
    }
    (!results.is_empty() && results.len() == count).then_some(results)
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
        let first = b"hgl-test-program [\"core:lists\",false]\n\
                      hgl-test-program [\"sdk:length\",false]\n\
                      hgl-test-program [\"sdk:other\",true]\n\
                      hgl-test-programs-complete 3\n";
        let failed = failures(first).unwrap();
        assert_eq!(
            failed,
            BTreeSet::from(["core:lists".to_owned(), "sdk:length".to_owned()])
        );
        let both = b"hgl-test-program [\"core:lists\",true]\n\
                     hgl-test-program [\"sdk:length\",true]\n\
                     hgl-test-programs-complete 2\n";
        assert!(covers(both, &failed));
        let missing = b"hgl-test-program [\"core:lists\",true]\nhgl-test-programs-complete 1\n";
        assert!(!covers(missing, &failed));
        let second_failure = b"hgl-test-program [\"core:lists\",true]\n\
                               hgl-test-program [\"sdk:length\",false]\n\
                               hgl-test-programs-complete 2\n";
        assert!(!covers(second_failure, &failed));
        assert!(failures(&first[..first.len() - 1]).is_none());
    }

    #[test]
    fn rejects_ambiguous_or_incomplete_reports() {
        for log in [
            "hgl-test-program [\"suite\",false]\nhgl-test-programs-complete 2\n",
            "hgl-test-program [\"suite\",false]\nhgl-test-program [\"suite\",true]\nhgl-test-programs-complete 2\n",
            "hgl-test-program [\"suite && other\",false]\nhgl-test-programs-complete 1\n",
        ] {
            assert!(failures(log.as_bytes()).is_none());
        }
    }
}
