//! The clean-head exception to single landing (hgl-ai#1799).
use super::MemberHead;
use crate::{Result, invalid};

pub(super) fn reason(value: &str) -> Result<&str> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > 1024
        || value.chars().any(char::is_control)
        || crate::precheck::sensitive(value)
    {
        return Err(invalid(
            "--with-clean needs a non-sensitive, single-line reason of 1 to 1024 bytes",
        ));
    }
    Ok(value)
}

pub(super) fn exception(
    repo: &str,
    id: u64,
    clean: &[&MemberHead],
    reason: Option<&str>,
) -> Result<Option<String>> {
    let Some(first) = clean.first() else {
        return Ok(None);
    };
    let Some(reason) = reason else {
        return Err(invalid(format!(
            "#{} is clean at {}: it lands singly (`hgl-ai land check`)",
            first.pr, first.head
        )));
    };
    let heads = clean
        .iter()
        .map(|m| format!("#{}@{}", m.pr, m.head))
        .collect::<Vec<_>>()
        .join(" ");
    Ok(Some(format!(
        "{repo} batch {id} --with-clean {heads}: {reason}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_heads_require_a_recorded_exception() {
        let at = MemberHead {
            pr: 5,
            head: "a".repeat(40),
        };
        assert_eq!(exception("repo", 1, &[], None).unwrap(), None);
        let error = exception("repo", 1, &[&at], None).unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("#5 is clean at {}: it lands singly", at.head))
        );
        assert!(reason("  ").is_err());
        assert!(reason("one\ntwo").is_err());
        assert_eq!(
            exception("repo", 1, &[&at], Some("coupled")).unwrap(),
            Some(format!("repo batch 1 --with-clean #5@{}: coupled", at.head))
        );
    }
}
