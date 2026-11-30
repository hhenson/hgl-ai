//! Render status Markdown, then sanitize the fragment before embedding it in a page.

use std::sync::LazyLock;

use ammonia::{Builder, Url, UrlRelative};
use pulldown_cmark::{Event, Options, Parser, html};

static SANITIZER: LazyLock<Builder<'static>> = LazyLock::new(|| {
    let mut builder = Builder::empty();
    builder
        .add_tags([
            "h1", "h2", "h3", "h4", "h5", "h6", "p", "br", "ul", "ol", "li", "strong", "em",
            "code", "pre", "a", "table", "thead", "tbody", "tr", "th", "td", "input",
        ])
        .generic_attributes(Default::default())
        .tag_attributes(Default::default())
        .add_tag_attributes("a", ["href"])
        .add_tag_attributes("ol", ["start"])
        .add_tag_attributes("input", ["checked"])
        .set_tag_attribute_value("input", "type", "checkbox")
        .set_tag_attribute_value("input", "disabled", "")
        .url_relative(UrlRelative::Deny)
        .url_schemes(["https"].into())
        .attribute_filter(|tag, attr, value| {
            if (tag, attr) == ("a", "href") {
                let url = Url::parse(value).ok()?;
                if url.origin().ascii_serialization() != "https://github.com"
                    || !url.username().is_empty()
                    || url.password().is_some()
                {
                    return None;
                }
                return Some(url.to_string().into());
            }
            Some(value.into())
        });
    builder
});

pub(super) fn to_html(body: &str) -> String {
    let source = hgl_ai_proto::redact::redact(body);
    let parser = Parser::new_ext(&source, Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS);
    let mut fragment = String::new();
    html::push_html(
        &mut fragment,
        parser.map(|event| match event {
            Event::Html(raw) | Event::InlineHtml(raw) => Event::Text(raw),
            Event::SoftBreak => Event::HardBreak,
            other => other,
        }),
    );
    SANITIZER.clean(&fragment).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_renders_markdown_tables_and_read_only_tasks() {
        let body = "# Heading\n\n**Bold** and *italic*\nline\n\n3. `code`\n\n- [x] done\n\n\
                    ```rust\n<a>\n```\n\n| x | y |\n|---|---|\n| 1 | 2 |\n\n[PR](https://github.com/org/repo)";
        let html = to_html(body);
        for want in [
            "<h1>Heading</h1>",
            "<strong>Bold</strong>",
            "<em>italic</em><br>",
            "<ol start=\"3\">",
            "<code>code</code>",
            "<ul>",
            "<input",
            "checked=\"\"",
            "disabled=\"\"",
            "type=\"checkbox\"",
            "<pre><code>&lt;a&gt;",
            "<table>",
            "<th>x</th>",
            "<td>2</td>",
            "href=\"https://github.com/org/repo\"",
        ] {
            assert!(html.contains(want), "missing {want} in {html}");
        }
    }

    #[test]
    fn server_displays_hostile_html_as_text_and_filters_link_destinations() {
        let html = to_html(
            "<script>alert(1)</script>\n\n<style>body{display:none}</style>\n\n\
            <b onclick='x'>literal</b>\n\n![image](https://github.com/img.png)\n\n\
            [js](javascript:alert(1)) [relative](/) [http](http://github.com/) \
            [lookalike](https://github.com.invalid/) [userinfo](https://github.com@elsewhere.invalid/)\n\ntoken=synthetic-secret",
        );
        for raw in [
            "<script",
            "<style",
            "<b ",
            "<img",
            "href=",
            "synthetic-secret",
        ] {
            assert!(!html.contains(raw), "{raw} in {html}");
        }
        for literal in [
            "&lt;script&gt;",
            "&lt;style&gt;",
            "&lt;b onclick=",
            "[redacted]",
        ] {
            assert!(html.contains(literal), "{literal} missing in {html}");
        }
    }
}
