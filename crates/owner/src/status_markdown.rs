//! The Markdown subset used by both console views and Slack status digests.

use std::fmt::Write;

use hgl_ai_proto::redact::redact;
use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag, TagEnd, html};

fn github_link(url: &str) -> bool {
    // Require an exact HTTPS authority. Exclude Slack's link delimiters too.
    (url == "https://github.com" || url.starts_with("https://github.com/"))
        && !url.chars().any(|c| {
            c.is_control() || c.is_whitespace() || matches!(c, '<' | '>' | '|' | '\\' | '"' | '\'')
        })
}

fn events(body: &str) -> impl Iterator<Item = Event<'_>> {
    use Event::*;
    let mut links = Vec::new();
    Parser::new(body).filter_map(move |event| {
        Some(match event {
            Html(s) | InlineHtml(s) => Text(s),
            SoftBreak => HardBreak,
            Start(Tag::CodeBlock(_)) => Start(Tag::CodeBlock(CodeBlockKind::Indented)),
            Start(Tag::Link {
                link_type,
                dest_url,
                ..
            }) => {
                let allowed = github_link(&dest_url);
                links.push(allowed);
                if !allowed {
                    return None;
                }
                Start(Tag::Link {
                    link_type,
                    dest_url,
                    title: "".into(),
                    id: "".into(),
                })
            }
            End(TagEnd::Link) if links.pop() == Some(true) => event,
            Start(
                Tag::Paragraph
                | Tag::Heading { .. }
                | Tag::List(_)
                | Tag::Item
                | Tag::Strong
                | Tag::Emphasis,
            )
            | End(
                TagEnd::Paragraph
                | TagEnd::Heading(_)
                | TagEnd::CodeBlock
                | TagEnd::List(_)
                | TagEnd::Item
                | TagEnd::Strong
                | TagEnd::Emphasis,
            )
            | Text(_)
            | Code(_)
            | HardBreak => event,
            _ => return None,
        })
    })
}

/// A safe HTML fragment. The parser's default options disable heading attributes.
pub fn to_html(markdown: &str) -> String {
    let mut out = String::new();
    html::push_html(&mut out, events(&redact(markdown)));
    out
}

pub fn slack_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn mrkdwn(body: &str) -> String {
    let mut out = String::new();
    let mut lists = Vec::new();
    let mut in_link = false;
    for event in events(body) {
        match event {
            Event::Start(Tag::Link { dest_url, .. }) => {
                let _ = write!(out, "<{}|", slack_escape(&dest_url));
                in_link = true;
            }
            Event::End(TagEnd::Link) => {
                out.push('>');
                in_link = false;
            }
            Event::Text(s) | Event::Code(s) if in_link => {
                out.push_str(&slack_escape(&s).replace('|', "｜"));
            }
            _ if in_link => {}
            Event::Text(s) => out.push_str(&slack_escape(&s)),
            Event::Code(s) => {
                let _ = write!(out, "`{}`", slack_escape(&s));
            }
            Event::HardBreak => out.push('\n'),
            Event::Start(Tag::Strong | Tag::Heading { .. }) | Event::End(TagEnd::Strong) => {
                out.push('*')
            }
            Event::Start(Tag::Emphasis) | Event::End(TagEnd::Emphasis) => out.push('_'),
            Event::End(TagEnd::Heading(_)) => out.push_str("*\n\n"),
            Event::End(TagEnd::Paragraph) => out.push_str("\n\n"),
            Event::Start(Tag::CodeBlock(_)) => out.push_str("```\n"),
            Event::End(TagEnd::CodeBlock) => out.push_str("```\n\n"),
            Event::Start(Tag::List(start)) => lists.push(start),
            Event::End(TagEnd::List(_)) => {
                lists.pop();
                out.push('\n');
            }
            Event::Start(Tag::Item) => {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                if let Some(Some(number)) = lists.last_mut() {
                    let _ = write!(out, "{number}. ");
                    *number += 1;
                } else {
                    out.push_str("• ");
                }
            }
            Event::End(TagEnd::Item) if !out.ends_with('\n') => out.push('\n'),
            _ => {}
        }
    }
    out.truncate(out.trim_end().len());
    out
}

/// Clip the source and render again if entity or reference expansion would overflow
/// the section. Cutting rendered mrkdwn could split an entity or leave a link open.
pub fn slack_preview(markdown: &str, budget: usize) -> String {
    if budget == 0 {
        return String::new();
    }
    let body = redact(markdown);
    let mut limit = body.len().min(budget);
    loop {
        let end = body.char_indices().nth(limit).map(|(i, _)| i);
        let mut formatted = mrkdwn(&body[..end.unwrap_or(body.len())]);
        if end.is_some() {
            formatted.push('…');
        }
        if formatted.chars().count() <= budget {
            return formatted;
        }
        limit /= 2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_subset_preserves_structure_in_html_and_slack() {
        let body = "## Landed\n\nOne **bold** and *italic* line\nand `code`.\n\n\
                    - A\n- B\n\n3. Three\n4. Four\n\n```rust\n<x>\n```\n\n\
                    [PR](https://github.com/org/repo/pull/1?a=1&b=2)";
        let html = to_html(body);
        for want in [
            "<h2>Landed</h2>",
            "<p>One <strong>bold</strong> and <em>italic</em> line<br />",
            "<code>code</code>",
            "<ul>",
            "<li>B</li>",
            "<ol start=\"3\">",
            "<li>Four</li>",
            "<pre><code>&lt;x&gt;\n</code></pre>",
            "<a href=\"https://github.com/org/repo/pull/1?a=1&amp;b=2\">PR</a>",
        ] {
            assert!(html.contains(want), "missing {want} in {html}");
        }
        assert_eq!(
            slack_preview(body, 3000),
            "*Landed*\n\nOne *bold* and _italic_ line\nand `code`.\n\n• A\n• B\n\n3. Three\n4. Four\n\n```\n&lt;x&gt;\n```\n\n<https://github.com/org/repo/pull/1?a=1&amp;b=2|PR>"
        );
    }

    #[test]
    fn hostile_status_is_inert_in_html_and_slack() {
        let body = "<script>alert(1)</script>\n\n<style>body{display:none}</style>\n\n\
                    inline <img src=x onerror=alert(1)> & <!channel> <@U123>\n\n\
                    [js](javascript:alert(1)) [offsite](https://github.com.invalid/) \
                    [userinfo](https://github.com@elsewhere.invalid/) [relative](//elsewhere.invalid/) \
                    ![image](https://github.com/org/repo/raw/img.svg) [pipe](https://github.com/a|b)\n\n\
                    token=synthetic-secret-value";
        let html = to_html(body);
        let slack = slack_preview(body, 3000);
        for out in [&html, &slack] {
            for raw in [
                "<script",
                "<style",
                "<img",
                "<!channel>",
                "<@U123>",
                "synthetic-secret-value",
                "javascript:",
                "elsewhere.invalid",
                "href=",
                "<https://",
            ] {
                assert!(!out.contains(raw), "{raw} in {out}");
            }
            for literal in [
                "&lt;script&gt;",
                "&lt;style&gt;",
                "&lt;img",
                "&lt;!channel&gt;",
                "&lt;@U123&gt;",
                "[redacted]",
                "offsite",
            ] {
                assert!(out.contains(literal), "{literal} missing in {out}");
            }
        }
    }
}
