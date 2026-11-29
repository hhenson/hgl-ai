//! Evidence checks for the mechanical pre-check.

use crate::bot::{self, Comment, NoteState};

/// Find the standing Ready from an allowed note author only when it names the exact full
/// head. A later clearing note invalidates the earlier Ready.
pub fn exact_ready<'a>(
    comments: &'a [Comment],
    authors: &[String],
    head: &str,
) -> Option<&'a Comment> {
    if head.len() != 40 || !head.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let allowed = bot::by_note_authors(comments, authors);
    let at = bot::ready_mark(&allowed, head).at?;
    let ready = comments
        .iter()
        .filter(|c| {
            c.created_at == at
                && bot::is_note_author(&c.author, authors)
                && bot::note_state(std::slice::from_ref(*c)) == Some(NoteState::Ready)
        })
        .last()?;
    let first = ready.body.lines().next()?;
    let re = regex::Regex::new(r"(?i)\bat\s+([0-9a-f]{7,40})\b").unwrap();
    let captures = re.captures(first)?;
    let sha = captures.get(1)?;
    if first[sha.end()..]
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }
    sha.as_str().eq_ignore_ascii_case(head).then_some(ready)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn comment(author: &str, body: &str, at: &str) -> Comment {
        Comment {
            author: author.into(),
            body: body.into(),
            created_at: at.into(),
            updated_at: at.into(),
        }
    }

    #[test]
    fn ready_requires_a_full_current_head_from_an_allowed_author() {
        let head = "1234567890abcdef1234567890abcdef12345678";
        let authors = vec!["fleet".into()];
        let full = format!("[codex] Ready: repo#1 at {head}");
        assert!(exact_ready(&[comment("fleet", &full, "1")], &authors, head).is_some());
        assert!(exact_ready(&[comment("stranger", &full, "1")], &authors, head).is_none());
        assert!(
            exact_ready(
                &[comment("fleet", &format!("{full}g"), "1")],
                &authors,
                head
            )
            .is_none()
        );
        assert!(
            exact_ready(
                &[comment("fleet", "[codex] Ready: repo#1 at 12345678", "1")],
                &authors,
                head
            )
            .is_none()
        );
        let moved = "2234567890abcdef1234567890abcdef12345678";
        assert!(exact_ready(&[comment("fleet", &full, "1")], &authors, moved).is_none());
        assert!(
            exact_ready(
                &[
                    comment("fleet", &full, "1"),
                    comment("fleet", "[codex] Sent back: findings", "2")
                ],
                &authors,
                head
            )
            .is_none()
        );
    }
}
