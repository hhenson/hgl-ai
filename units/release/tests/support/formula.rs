//! The formula of hgl-ai in a small form.

pub const TARGETS: [&str; 3] = [
    "aarch64-apple-darwin",
    "aarch64-unknown-linux-musl",
    "x86_64-unknown-linux-musl",
];

/// The template of the formula of hgl-ai.
pub fn template() -> String {
    let mut text = "class HglAi < Formula\n".to_owned();
    for on in TARGETS {
        let base = "https://pages.example/{{repo}}/releases/download/{{version}}";
        text += &format!("  url \"{base}/hgl-ai-{{{{version}}}}-{on}.tar.gz\"\n");
        text += &format!("  sha256 \"{{{{sha256:{on}}}}}\"\n");
    }
    text + "  license \"MIT\"\n\nend\n"
}
