use super::*;

/// A secret file: present, and readable by its owner only.
fn secret_check(sys: &dyn System, name: &str, shown: &str) -> Check {
    let p = sys.env().expand(shown);
    match sys.mode(&p) {
        Err(_) => Check::fail(
            name,
            format!("no {shown}"),
            format!("write it, then `chmod 600 {shown}`"),
        ),
        Ok(m) if !token::mode_ok(m) => Check::fail(
            name,
            format!("{shown} has mode {m:o}"),
            format!("`chmod 600 {shown}`"),
        ),
        Ok(_) => Check::ok(name, shown.to_string()),
    }
}

/// `[console]`: who can sign in, how, and the secrets beside the configuration.
pub(super) fn console_checks(sys: &dyn System, c: &hgl_ai_config::Console) -> Vec<Check> {
    let mut out = Vec::new();
    let missing = c.missing_handles();
    let no_email = c.without_email();
    let members = c.members().unwrap_or_default();
    out.push(if c.users.is_empty() {
        Check::warn(
            "console users",
            "nobody may sign in",
            "add `{ email = \"<email>\", handle = \"<name>\" }` to [console] users",
        )
    } else if !no_email.is_empty() {
        let fixes: Vec<String> = members
            .iter()
            .filter(|m| m.email.is_none())
            .map(|m| {
                let mut f = format!(
                    "{{ email = \"<email>\", handle = \"{}\"",
                    m.handle.as_deref().unwrap_or("<name>")
                );
                for (k, v) in [
                    ("github", &m.github),
                    ("apple", &m.apple),
                    ("google", &m.google),
                ] {
                    if let Some(v) = v {
                        f.push_str(&format!(", {k} = \"{v}\""));
                    }
                }
                f.push_str(" }");
                f
            })
            .collect();
        Check::fail(
            "console users",
            format!(
                "no email for {}: a user is keyed by email",
                no_email.join(", ")
            ),
            format!("write {}", fixes.join(", ")),
        )
    } else if !missing.is_empty() {
        Check::warn(
            "console users",
            format!(
                "no handle for {}: their words are signed by email",
                missing.join(", ")
            ),
            "add `handle = \"<the name they sign with>\"` (OWN-10)",
        )
    } else {
        let names: Vec<String> = members
            .iter()
            .map(|m| {
                let h = m.handle.as_deref().unwrap_or("?");
                let note = if h.chars().count() > 12 {
                    "; a shorter handle reads better"
                } else {
                    ""
                };
                format!("{h} ({}){note}", m.key)
            })
            .collect();
        Check::ok("console users", names.join(", "))
    });
    if c.github.is_none() && c.apple.is_none() && c.google.is_none() {
        out.push(Check::warn(
            "console sign-in",
            "no GitHub, Apple or Google app: a first sign-in or a new device cannot enrol a passkey",
            "set [console.github], [console.apple] or [console.google] (docs/install.md)",
        ));
    }
    if let Some(g) = &c.google {
        out.push(secret_check(sys, "console google", &g.secret_file));
    }
    if let Some(g) = &c.github {
        out.push(secret_check(sys, "console github", &g.secret_file));
    }
    if let Some(a) = &c.apple {
        out.push(secret_check(sys, "console apple", &a.key_file));
    }
    match (&c.tls_cert, &c.tls_key) {
        (Some(cert), Some(key)) => {
            let p = sys.env().expand(cert);
            out.push(if sys.exists(&p) {
                Check::ok("console tls", format!("{cert} for {}", c.url))
            } else {
                Check::fail(
                    "console tls",
                    format!("no {cert}"),
                    "write the certificate for the console's name",
                )
            });
            out.push(secret_check(sys, "console tls key", key));
        }
        _ => out.push(Check::ok(
            "console tls",
            format!(
                "plain HTTP on {} behind a TLS proxy for {}",
                c.listen, c.url
            ),
        )),
    }
    if c.notify.is_empty() {
        out.push(Check::warn(
            "console notify",
            "no channel: p1 questions show only in the console",
            "add [[console.notify]] (ntfy, slack, email)",
        ));
    }
    for n in &c.notify {
        match n {
            hgl_ai_config::Notify::Ntfy {
                token_file: Some(t),
                ..
            } => out.push(secret_check(sys, "console notify ntfy", t)),
            hgl_ai_config::Notify::Slack { webhook_file } => {
                out.push(secret_check(sys, "console notify slack", webhook_file))
            }
            hgl_ai_config::Notify::Email {
                password_file: Some(p),
                ..
            } => out.push(secret_check(sys, "console notify email", p)),
            _ => {}
        }
    }
    out
}
