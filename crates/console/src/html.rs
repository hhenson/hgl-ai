//! Server-rendered pages: escaping, the page frame and small pieces. Every value from
//! the hub or a form passes through [`esc`]; nothing else builds HTML.

/// Escape text for HTML element content and quoted attribute values.
pub fn esc(s: &str) -> String {
    let mut output = String::with_capacity(s.len());
    pulldown_cmark_escape::escape_html(&mut output, s).expect("writing to a string");
    output
}

/// Sign-in and enrolment are available before the authenticated SPA loads.
pub fn page(title: &str, body: &str) -> String {
    let title = esc(title);
    format!(
        "<!doctype html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <meta name=\"color-scheme\" content=\"light dark\"><title>{title} · hgl-ai console</title>\
         <script src=\"/app/assets/theme-v1.js\"></script>\
         <link rel=\"stylesheet\" href=\"/app/signin.css\">\
         <script src=\"/app/passkey.js\" defer></script></head><body>\
         <a class=\"skip\" href=\"#main\">Skip to content</a><header>hgl-ai console</header>\
         <main id=\"main\"><h1>{title}</h1>{body}</main></body></html>"
    )
}
