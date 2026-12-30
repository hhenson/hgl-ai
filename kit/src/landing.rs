//! Common wording for landing status and pull request comments.

/// Render one omitted or waived need before the caller wraps or limits it.
pub fn exception(exception: &serde_json::Value) -> String {
    let field = |k: &str| exception[k].as_str().unwrap_or_default();
    let mut line = format!("{} {}", field("kind"), field("proof"));
    if let Some(by) = exception["by"].as_str() {
        line += &format!(" by {by}")
    }
    if let Some(until) = exception["until"].as_str() {
        line += &format!(" until {until}")
    }
    if let Some(reason) = exception["reason"].as_str() {
        line += &format!(" — {reason}")
    }
    line
}
