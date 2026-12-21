//! Offline ExecStart checks from v2 forge/install.rs. No manager calls.

fn exec_words(v: &str) -> Option<Vec<String>> {
    fn hex(chars: &mut std::str::Chars<'_>, n: usize) -> Option<u32> {
        let mut x = 0u32;
        for _ in 0..n {
            x = x.checked_mul(16)? + chars.next()?.to_digit(16)?;
        }
        Some(x)
    }
    let mut words: Vec<Vec<u8>> = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    let mut have = false;
    let mut quote: Option<char> = None;
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (None, c) if c.is_whitespace() => {
                if have {
                    words.push(std::mem::take(&mut cur));
                    have = false;
                }
            }
            (None, '"' | '\'') => {
                quote = Some(c);
                have = true;
            }
            (Some(q), c) if c == q => quote = None,
            (_, '\\') => {
                have = true;
                let e = chars.next()?;
                match e {
                    'a' => cur.push(7),
                    'b' => cur.push(8),
                    'f' => cur.push(12),
                    'n' => cur.push(10),
                    'r' => cur.push(13),
                    't' => cur.push(9),
                    'v' => cur.push(11),
                    's' => cur.push(b' '),
                    '\\' | '"' | '\'' => cur.push(e as u8),
                    'x' => cur.push(u8::try_from(hex(&mut chars, 2)?).ok()?),
                    '0'..='7' => {
                        let mut n = e.to_digit(8)?;
                        for _ in 0..2 {
                            n = n * 8 + chars.next()?.to_digit(8)?;
                        }
                        cur.push(u8::try_from(n).ok()?);
                    }
                    'u' | 'U' => {
                        let ch = char::from_u32(hex(&mut chars, if e == 'u' { 4 } else { 8 })?)?;
                        let mut buf = [0u8; 4];
                        cur.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    }
                    _ => return None,
                }
            }
            (_, c) => {
                let mut buf = [0u8; 4];
                cur.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                have = true;
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if have {
        words.push(cur);
    }
    let words = words
        .into_iter()
        .map(|w| String::from_utf8(w).ok().filter(|w| !w.contains('\0')))
        .collect::<Option<Vec<_>>>()?;
    (!words.iter().any(|w| w == ";")).then_some(words)
}

/// `--config <path>` among a command's words; the last one wins, as the forge reads its flags. A
/// path that holds a specifier (`%`) or a variable (`$`) is not a path the install can compare:
/// `None`, which every caller treats as "cannot be established".
fn config_from_words(words: &[String]) -> Option<String> {
    let mut found = None;
    // The program is not a flag. Expansion elsewhere in the command
    // could inject a later override, even with a literal path.
    let (program, args) = words.split_first()?;
    if !program.starts_with('/') || words.iter().any(|w| w.contains(['%', '$']) || w == "--") {
        return None;
    }
    let mut it = args.iter();
    while let Some(w) = it.next() {
        if matches!(w.as_str(), "--config" | "-c") {
            found = it.next().cloned();
        } else if let Some(v) = w
            .strip_prefix("--config=")
            .or_else(|| w.strip_prefix("-c="))
        {
            found = Some(v.to_string());
        }
    }
    found.filter(|p| !p.is_empty())
}

struct Service {
    user: String,
    working: String,
    words: Vec<String>,
}

/// User, working directory and words of the effective `ExecStart` of a unit's text, files and drop-ins in order,
/// read as systemd reads them: only `[Service]` counts, a key may have white space before and
/// after its `=`, a backslash at the end of a line continues it, `#` and `;` start comment
/// lines, an empty `ExecStart=` clears the commands before it, and a command's prefix
/// characters (`@-:+!`) are not part of it (`@` also names an argv[0] that is not the program).
/// `None` when any of that cannot be established.
fn service(unit_text: &str) -> Option<Service> {
    // Logical lines: a backslash that ends a line joins the next line (as one space, the next
    // line's own white space kept). A comment line that ends in a backslash, a comment line inside
    // a continuation, and a continuation that ends the text are read differently by different
    // systemd versions: refused.
    let mut logical: Vec<String> = Vec::new();
    let mut carry: Option<String> = None;
    for raw in unit_text.lines() {
        let comment = raw.trim_start().starts_with(['#', ';']);
        if comment && (raw.ends_with('\\') || carry.is_some()) {
            return None;
        }
        let continues = (raw.len() - raw.trim_end_matches('\\').len()) % 2 == 1;
        let text = if continues {
            &raw[..raw.len() - 1]
        } else {
            raw
        };
        let joined = match carry.take() {
            Some(mut c) => {
                c.push(' ');
                c.push_str(text);
                c
            }
            None => text.to_string(),
        };
        if continues {
            carry = Some(joined);
        } else {
            logical.push(joined);
        }
    }
    if carry.is_some() {
        return None;
    }
    let mut section = String::new();
    let mut user = String::new();
    let mut working = String::new();
    let mut commands: Vec<String> = Vec::new();
    for l in logical.iter().map(|l| l.trim()) {
        if l.is_empty() || l.starts_with(['#', ';']) {
            continue;
        }
        if let Some(name) = l.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
            section = name.to_string();
            continue;
        }
        if section != "Service" {
            continue;
        }
        let (key, value) = l.split_once('=')?;
        let v = value.trim();
        match key.trim() {
            "User" => user = v.to_owned(),
            "WorkingDirectory" => working = v.to_owned(),
            "ExecStart" if v.is_empty() => commands.clear(),
            "ExecStart" => commands.push(v.to_string()),
            // This offline format cannot establish the mapping from paths
            // in another root or mounts to the operator's reviewed paths.
            "RootDirectory"
            | "RootImage"
            | "BindPaths"
            | "BindReadOnlyPaths"
            | "TemporaryFileSystem"
            | "MountImages"
            | "ExtensionImages"
            | "ExtensionDirectories"
            | "InaccessiblePaths"
            | "RootEphemeral"
            | "MountAPIVFS"
            | "PrivateMounts"
            | "JoinsNamespaceOf"
                if !v.is_empty() =>
            {
                return None;
            }
            _ => (),
        }
    }
    // A service runs one start command. A list of several (a repeated assignment with no reset
    // between) is a unit the manager would not load as a service, and which of them is the
    // forge cannot be established.
    let [command] = <[String; 1]>::try_from(commands).ok()?;
    // systemd interprets prefixes on the decoded first word. A repeated
    // prefix remains part of the executable, no longer an absolute path.
    let mut words = exec_words(&command)?;
    let first = words.first_mut()?;
    let program = first.trim_start_matches(['@', '-', ':']);
    let prefix = &first[..first.len() - program.len()];
    if !program.starts_with('/')
        || program.ends_with('/')
        || prefix
            .chars()
            .enumerate()
            .any(|(i, c)| prefix[..i].contains(c))
    {
        return None;
    }
    let argv0 = prefix.contains('@');
    *first = program.to_owned();
    if argv0 {
        words.get(1)?;
        words.remove(1);
    }
    Some(Service {
        user,
        working,
        words,
    })
}

/// Only the direct v2 launch can be compared offline. A wrapper or extra
/// work-path flag might select different settings despite a matching -c.
pub(super) fn matches(unit: &str, binary: &str, run_user: &str, data_dir: &str, ini: &str) -> bool {
    let Some(Service {
        user,
        working,
        words,
    }) = service(unit)
    else {
        return false;
    };
    let [program, verb, args @ ..] = words.as_slice() else {
        return false;
    };
    if user != run_user
        || program != binary
        || verb != "web"
        || working.trim_end_matches('/') != data_dir.trim_end_matches('/')
    {
        return false;
    }
    let direct = match args {
        [flag, _] => matches!(flag.as_str(), "--config" | "-c"),
        [flag] => flag.starts_with("--config=") || flag.starts_with("-c="),
        _ => false,
    };
    direct && config_from_words(&words).as_deref() == Some(ini)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit_config_path(text: &str) -> Option<String> {
        config_from_words(&service(text)?.words)
    }

    #[test]
    fn only_the_reviewed_direct_launch_matches() {
        let unit = "[Service]\nUser=svc\nWorkingDirectory=/data\nExecStart=/x web -c=/a";
        let check = |text: &str| matches(text, "/x", "svc", "/data", "/a");
        assert!(check(unit));
        for other in [
            unit.replace("/x", "/y"),
            unit.replace("/x", "+/x"),
            unit.replace("/x", "!/x"),
            unit.replace("web", "dump"),
            unit.replace("web", "web --work-path /other"),
            format!("{unit}\n[Service]\nUser=other"),
            format!("{unit}\n[Service]\nUser="),
        ] {
            assert!(!check(&other));
        }
    }

    #[test]
    fn check_working_directory_namespace_and_systemd_syntax() {
        let unit = "[Service]\nUser=svc\nWorkingDirectory=/data\nExecStart=/x web -c=/a";
        let check = |text: &str| matches(text, "/x", "svc", "/data", "/a");
        for directive in [
            "WorkingDirectory=/other",
            "WorkingDirectory=",
            "WorkingDirectory=%h",
            "RootDirectory=/other",
            "RootImage=/image",
            "BindPaths=/other:/data",
            "BindReadOnlyPaths=/y:/x",
            "TemporaryFileSystem=/data",
            "MountImages=/image:/data",
            "ExtensionDirectories=/overlay",
        ] {
            assert!(
                !check(&format!("{unit}\n[Service]\n{directive}")),
                "{directive}"
            );
        }
        assert!(check(&format!(
            "{unit}\n[Service]\nWorkingDirectory=/other\nWorkingDirectory=/data/"
        )));
        assert!(!check(&unit.replace("[Service]", "[ Service ]")));
        for program in ["--/x", "::/x", "@@/x name", "- /x", "/x/"] {
            assert!(!check(&unit.replace("/x", program)));
        }
        assert!(!matches(
            &unit.replace("/x", "/x/"),
            "/x/",
            "svc",
            "/data",
            "/a"
        ));
        // A pair of backslashes ends a logical line. The User setting
        // that follows is independent of the previous directive.
        assert!(!check(&format!("{unit}\nEnvironment=X=\\\\\nUser=other")));
        assert!(check(&format!("{unit}\nEnvironment=X=\\\nUser=other")));
    }

    #[test]
    fn the_exec_start_is_read_as_systemd_reads_it() {
        let cfg = |text: &str| unit_config_path(text);
        let svc = |body: &str| format!("[Unit]\nDescription=x\n[Service]\n{body}\n");
        // Plain, with the option before or after, and `=` form.
        assert_eq!(
            cfg(&svc("ExecStart=/x web --config /a/app.ini")),
            Some("/a/app.ini".into())
        );
        assert_eq!(
            cfg(&svc("ExecStart=/x web --config=/a/app.ini --x")),
            Some("/a/app.ini".into())
        );
        // White space around the `=`, and a reset written the same way.
        assert_eq!(
            cfg(&svc(
                "ExecStart=/x web --config /a/app.ini\nExecStart  =\nExecStart   =   /x web --config /b/app.ini"
            )),
            Some("/b/app.ini".into())
        );
        assert_eq!(
            cfg(&svc("ExecStart=/x web --config /a/app.ini\nExecStart =")),
            None,
            "reset to nothing"
        );
        // Continuation lines, comments, and a command's prefix characters.
        assert_eq!(
            cfg(&svc("ExecStart=/x web \\\n   --config /a/app.ini")),
            Some("/a/app.ini".into())
        );
        assert_eq!(
            cfg(&svc(
                "# ExecStart=/x --config /no\n; ExecStart=/x --config /no2\nExecStart=-/x web --config /a/app.ini"
            )),
            Some("/a/app.ini".into())
        );
        assert_eq!(
            cfg(&svc("ExecStart=@/x argv0 web --config /a/app.ini")),
            Some("/a/app.ini".into())
        );
        // Quotes group; the last --config wins; other keys and other sections do not count.
        assert_eq!(
            cfg(&svc("ExecStart=/x web --config \"/a b/app.ini\"")),
            Some("/a b/app.ini".into())
        );
        // Two commands with no reset between are a list; which is the forge cannot be said.
        assert_eq!(
            cfg(&svc(
                "ExecStart=/x web --config /a/app.ini\nExecStart=/y web --config /a/app.ini"
            )),
            None
        );
        assert_eq!(
            cfg(&svc("ExecStart=/x --config /a/1.ini --config /a/2.ini")),
            Some("/a/2.ini".into())
        );
        assert_eq!(cfg(&svc("ExecStartPre=/x --config /pre.ini")), None);
        assert_eq!(cfg("[Install]\nExecStart=/x --config /a/app.ini\n"), None);
        // What cannot be established is None: a specifier or variable in the path, bad quoting.
        assert_eq!(cfg(&svc("ExecStart=/x --config %h/app.ini")), None);
        assert_eq!(cfg(&svc("ExecStart=/x --config $CONF")), None);
        assert_eq!(cfg(&svc("ExecStart=/x --config \"/a/app.ini")), None);
    }

    #[test]
    fn systemd_escapes_and_continued_lines_are_decoded_or_refused() {
        let cfg = |text: &str| unit_config_path(text);
        let svc = |body: &str| format!("[Service]\n{body}\n");
        // Escapes decode the way systemd decodes them, in either kind of quote or none.
        assert_eq!(
            cfg(&svc(r"ExecStart=/x --config /a\x2fapp.ini")),
            Some("/a/app.ini".into())
        );
        assert_eq!(
            cfg(&svc(r"ExecStart=/x --config '/a\057app.ini'")),
            Some("/a/app.ini".into())
        );
        assert_eq!(
            cfg(&svc(r#"ExecStart=/x --config "/a\sb/app.ini""#)),
            Some("/a b/app.ini".into())
        );
        assert_eq!(
            cfg(&svc(r"ExecStart=/x --config /aé/app.ini")),
            Some("/a\u{e9}/app.ini".into())
        );
        // An escaped quote or backslash is a character, not syntax; an escaped space is one word.
        assert_eq!(
            cfg(&svc(r"ExecStart=/x --config /a\\b.ini")),
            Some(r"/a\b.ini".into())
        );
        assert_eq!(
            cfg(&svc(r"ExecStart=/x --config /a\sb.ini")),
            Some("/a b.ini".into())
        );
        // An escape that hides a `%` or `$` is still a specifier or variable to the service.
        assert_eq!(cfg(&svc(r"ExecStart=/x --config \x25h/app.ini")), None);
        // What is not a path or not decodable is refused: an unknown escape, a truncated one, a
        // byte that is not UTF-8, a NUL, a second command.
        for bad in [
            r"ExecStart=/x --config /a\qb.ini",
            r"ExecStart=/x --config /a\x2",
            r"ExecStart=/x --config /a\xffb.ini",
            r"ExecStart=/x --config /a\000b.ini",
            r"ExecStart=/x --config /a/app.ini ; /y --config /b/app.ini",
        ] {
            assert_eq!(cfg(&svc(bad)), None, "{bad}");
        }
        // A continuation keeps the next line's own white space (inside quotes it is part of the
        // word), and a trailing backslash with white space after it continues nothing.
        assert_eq!(
            cfg(&svc("ExecStart=/x --config \"/a\\\n b/app.ini\"")),
            Some("/a  b/app.ini".into())
        );
        assert_eq!(
            cfg(&svc(
                "ExecStart=/x --config /a/app.ini \\ \nExecStart=\nExecStart=/x --config /b/app.ini"
            )),
            Some("/b/app.ini".into()),
            "a backslash that is followed by a space continues nothing: the next line is its own"
        );
        // A comment that ends in a backslash, a comment inside a continuation, and a
        // continuation that ends the text are read differently by different systemd versions.
        for bad in [
            "# note \\\nExecStart=/x --config /a/app.ini",
            "ExecStart=/x \\\n# note\n  --config /a/app.ini",
            "ExecStart=/x --config /a/app.ini \\",
            "; x \\\nExecStart=/x --config /a/app.ini",
        ] {
            assert_eq!(cfg(&svc(bad)), None, "{bad}");
        }
    }
    #[test]
    fn ambiguous_overrides_are_not_literal_paths() {
        let cfg = |args: &str| unit_config_path(&format!("[Service]\nExecStart=/x web {args}"));
        for args in [
            "--config /a $OPTIONS",
            "-- --config /a",
            "--config /a -c",
            "--config /a %i",
        ] {
            assert_eq!(cfg(args), None);
        }
        assert_eq!(cfg("--config /a -c=/b"), Some("/b".into()));
    }
}
