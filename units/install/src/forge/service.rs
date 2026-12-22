//! Offline ExecStart checks from v2 forge/install.rs. No manager calls.

use super::adopt::name_ok;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

// systemd's WHITESPACE. Other characters, including NBSP, belong to the word.
const SPACE: [char; 4] = [' ', '\t', '\n', '\r'];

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
            (None, c) if SPACE.contains(&c) => {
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

/// The assignments to Forgejo's own variables in an `Environment=` value. A specifier in a name
/// could still expand to such a variable. `None` when the value cannot be read.
fn forgejo_variables(value: &str) -> Option<Vec<(String, String)>> {
    let mut found = Vec::new();
    for word in exec_words(value)? {
        let (name, value) = word.split_once('=')?;
        if name.is_empty() || name.contains('%') {
            return None;
        }
        if name.starts_with("FORGEJO_") || name.starts_with("GITEA_") {
            found.push((name.to_owned(), value.to_owned()));
        }
    }
    Some(found)
}

/// A group that the check can read, whether or not the service may have it. systemd takes only
/// digits as an id: a `u32` without leading zeros that is not one of the two reserved values.
fn group_readable(name: &str) -> bool {
    if name.bytes().all(|b| b.is_ascii_digit()) {
        return name == "0"
            || !name.starts_with('0')
                && name
                    .parse()
                    .is_ok_and(|id: u32| id != u32::MAX && id != u32::from(u16::MAX));
    }
    name == "root" || name_ok(name)
}

fn boolean(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "1" | "yes" | "y" | "true" | "t" | "on" => Some(true),
        "0" | "no" | "n" | "false" | "f" | "off" => Some(false),
        _ => None,
    }
}

#[derive(Default)]
enum ProtectSystem {
    #[default]
    Off,
    Yes,
    Full,
    Strict,
}

enum Access {
    Read,
    Write,
    Execute,
}

#[derive(Default)]
pub(super) struct Sandbox {
    dynamic_user: bool,
    protect_system: ProtectSystem,
    directories: BTreeSet<PathBuf>,
    inaccessible: Vec<String>,
    no_exec: Vec<String>,
    exec: Vec<String>,
    read_write: Vec<String>,
    read_only: Vec<String>,
    private_tmp: bool,
    hide_home: bool,
    read_only_home: bool,
}

impl Sandbox {
    // systemd v257 exec-invoke.c adds bind mounts for managed directories.
    // Keep each list separate through drop-in resets. Aliases, specifiers
    // and overlapping entries need the manager's path resolution.
    fn managed(&mut self, base: &str, assignments: &[&str]) -> Option<()> {
        for value in assignments {
            if value.contains(['%', '\\']) {
                return None;
            }
            for word in exec_words(value)? {
                let read_only = word.ends_with("::ro");
                let name = word.strip_suffix("::ro").unwrap_or(&word);
                if name.contains(':')
                    || base.len() + 1 + name.len() >= 4096
                    || name
                        .split('/')
                        .any(|p| p.len() > 255 || matches!(p, "" | "." | ".."))
                    || Path::new(name).starts_with("private")
                {
                    return None;
                }
                let path = format!("{base}/{name}");
                if !self.directories.insert(PathBuf::from(&path)) {
                    return None;
                }
                if read_only {
                    self.read_only.push(path);
                } else {
                    self.read_write.push(path);
                }
            }
        }
        Some(())
    }

    fn blocks_file(&self, path: &str, access: Access) -> bool {
        // A managed directory also requires all its parents to be directories.
        self.directories.iter().any(|dir| dir.starts_with(path)) || self.blocks(path, access)
    }

    pub(super) fn file_readable(&self, path: &str) -> bool {
        !self.blocks_file(path, Access::Read)
    }

    pub(super) fn directory_writable(&self, path: &Path) -> bool {
        path.to_str()
            .is_some_and(|path| !self.blocks(path, Access::Write))
    }

    pub(super) fn sqlite_writable(&self, work: &str, value: &str) -> bool {
        // Forgejo builds a file URI from the interpolated PATH. Check the
        // original spelling for an authority or escapes before comparing
        // the filename with literal mount paths.
        if value.starts_with("//")
            || value.contains(['%', '?', '#'])
            || value.ends_with('/')
            || value.ends_with("/.")
            || value == "."
            || value
                .get(..5)
                .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"))
            || value == ":memory:"
        {
            return false;
        }
        // SQLite can create, replace or remove siblings even when the main
        // database already exists. A mount may also target one file alone.
        let path = Path::new(work).join(value);
        let Some(parent) = path.parent().and_then(Path::to_str) else {
            return false;
        };
        !self.blocks(parent, Access::Write)
            && ["", "-journal", "-wal", "-shm"].iter().all(|suffix| {
                !self.blocks_file(&format!("{}{suffix}", path.display()), Access::Write)
            })
    }

    // A new assignment appends mounts. An empty assignment clears the list.
    // Resolve only literal absolute paths, never specifiers or optional mounts.
    fn mounts(list: &mut Vec<String>, value: &str) -> Option<()> {
        if value.is_empty() {
            list.clear();
        } else {
            // Mount directives unquote but do not apply ExecStart's C escapes.
            if value.contains('\\') {
                return None;
            }
            for word in exec_words(value)? {
                if !word.starts_with('/')
                    || word.contains('%')
                    || word.split('/').any(|p| p == "..")
                {
                    return None;
                }
                list.push(word);
            }
        }
        Some(())
    }

    fn blocks(&self, path: &str, access: Access) -> bool {
        // Mount points relative to the service root, as listed in systemd's
        // namespace.c. Compare path components, including for repeated slashes.
        let Ok(relative) = Path::new(path).strip_prefix("/") else {
            return true;
        };
        let under = |mount: &str| relative.starts_with(mount);
        if self.private_tmp && (under("tmp") || under("var/tmp")) {
            return true;
        }
        let home = ["home", "root", "run/user"].into_iter().find(|p| under(p));
        if self.hide_home && home.is_some() {
            return true;
        }
        // Compare mount depths independently for visibility, execution
        // and writes. A child cannot reopen an inaccessible parent.
        let depth = |mount: &str| Path::new(mount).components().count();
        let path = Path::new(path);
        let deepest = |mounts: &[String]| {
            mounts
                .iter()
                .filter(|p| path.starts_with(p))
                .map(|p| depth(p))
                .max()
                .unwrap_or(0)
        };
        if deepest(&self.inaccessible) > 0 {
            return true;
        }
        match access {
            Access::Read => return false,
            Access::Execute => {
                let denied = deepest(&self.no_exec);
                return denied > 0 && deepest(&self.exec) <= denied;
            }
            Access::Write => {}
        }
        // systemd v257 namespace.c protect_system_*_table. Strict mounts
        // the root read-only but delegates home and API mounts separately.
        let system: &[&str] = match self.protect_system {
            ProtectSystem::Off => &[],
            ProtectSystem::Yes => &["/usr", "/boot", "/efi"],
            ProtectSystem::Full => &["/usr", "/boot", "/efi", "/etc"],
            ProtectSystem::Strict
                if home.is_some() || under("dev") || under("proc") || under("sys") =>
            {
                &[]
            }
            ProtectSystem::Strict => &["/"],
        };
        // Require a strictly more specific writable mount. An exception
        // to one setting cannot clear a deeper restriction from another.
        let protected = home
            .filter(|_| self.read_only_home)
            .map_or(0, |mount| 1 + depth(mount));
        let system = system
            .iter()
            .find(|p| path.starts_with(p))
            .map_or(0, |p| depth(p));
        let read_only = system.max(protected).max(deepest(&self.read_only));
        read_only > 0 && deepest(&self.read_write) <= read_only
    }
}

struct Service {
    sandbox: Sandbox,
    user: String,
    working: String,
    /// Each `FORGEJO_*` and `GITEA_*` assignment, also one that a later one replaces.
    variables: Vec<(String, String)>,
    words: Vec<String>,
}

/// User, working directory and words of the effective `ExecStart` of a unit's text, files and drop-ins in order,
/// read as systemd reads them: only `[Service]` counts, a key may have white space before and
/// after its `=`, a backslash at the end of a line continues it, `#` and `;` start comment
/// lines, an empty `ExecStart=` clears the commands before it, and a command's prefix
/// characters (`@-:+!`) are not part of it (`@` also names an argv[0] that is not the program).
/// `None` when any of that cannot be established.
fn service(unit_text: &str) -> Option<Service> {
    // The operator supplies concatenated text, so only the first byte
    // order mark has a known file boundary. Never skip a possible header.
    let unit_text = unit_text.strip_prefix('\u{feff}').unwrap_or(unit_text);
    if unit_text.contains('\u{feff}') {
        return None;
    }
    // Logical lines: a backslash that ends a line joins the next line (as one space, the next
    // line's own white space kept). A comment line that ends in a backslash, a comment line inside
    // a continuation, and a continuation that ends the text are read differently by different
    // systemd versions: refused.
    let mut logical: Vec<String> = Vec::new();
    let mut carry: Option<String> = None;
    for raw in unit_text.lines() {
        if raw.contains('\r') {
            return None;
        }
        let start = raw.trim_start_matches(SPACE);
        // A continuation stops at the end of its source file. The combined
        // copy cannot tell a continuation from the next drop-in's header.
        if carry.is_some() && start.starts_with('[') {
            return None;
        }
        let comment = start.starts_with(['#', ';']);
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
    let mut sandbox = Sandbox::default();
    let mut managed = BTreeMap::<&str, Vec<&str>>::new();
    let mut user = String::new();
    let mut working = String::new();
    let mut commands: Vec<String> = Vec::new();
    let mut variables = Vec::new();
    let mut group = String::new();
    let mut supplementary: Vec<&str> = Vec::new();
    // Settings that are refused while they have a value, after any reset.
    let mut refused = BTreeSet::new();
    for l in logical.iter().map(|l| l.trim_matches(SPACE)) {
        if l.is_empty() || l.starts_with(['#', ';']) {
            continue;
        }
        // Read every section's lines. A header or a line that systemd does not
        // accept could otherwise hide the [Service] settings that follow it.
        if let Some(header) = l.strip_prefix('[') {
            let name = header.strip_suffix(']')?;
            if name.is_empty()
                || name.contains(['[', ']', '"', '\'', '\\'])
                || name.contains(|c: char| c.is_ascii_control())
            {
                return None;
            }
            section = name.to_string();
            continue;
        }
        let (key, value) = l.split_once('=')?;
        let key = key.trim_matches(SPACE);
        if key.is_empty() {
            return None;
        }
        if section != "Service" {
            continue;
        }
        let v = value.trim_matches(SPACE);
        match key {
            "DynamicUser" => sandbox.dynamic_user = boolean(v)?,
            key @ ("StateDirectory"
            | "RuntimeDirectory"
            | "CacheDirectory"
            | "LogsDirectory"
            | "ConfigurationDirectory") => {
                let list = managed.entry(key).or_default();
                if v.is_empty() {
                    list.clear();
                } else {
                    list.push(v);
                }
            }
            "ProtectSystem" => {
                sandbox.protect_system = match v {
                    "full" => ProtectSystem::Full,
                    "strict" => ProtectSystem::Strict,
                    _ if boolean(v)? => ProtectSystem::Yes,
                    _ => ProtectSystem::Off,
                };
            }
            "InaccessiblePaths" | "InaccessibleDirectories" => {
                Sandbox::mounts(&mut sandbox.inaccessible, v)?
            }
            "NoExecPaths" => Sandbox::mounts(&mut sandbox.no_exec, v)?,
            "ExecPaths" => Sandbox::mounts(&mut sandbox.exec, v)?,
            "ReadWritePaths" | "ReadWriteDirectories" => {
                Sandbox::mounts(&mut sandbox.read_write, v)?
            }
            "ReadOnlyPaths" | "ReadOnlyDirectories" => Sandbox::mounts(&mut sandbox.read_only, v)?,
            "PrivateTmp" => {
                sandbox.private_tmp = match v {
                    "connected" | "disconnected" => true,
                    _ => boolean(v)?,
                }
            }
            "ProtectHome" => {
                sandbox.read_only_home = v == "read-only";
                sandbox.hide_home = match v {
                    "tmpfs" => true,
                    "read-only" => false,
                    _ => boolean(v)?,
                };
            }
            "User" => user = v.to_owned(),
            // systemd refuses a unit for each name that it cannot read, also one
            // that a later assignment replaces.
            "Group" if !v.is_empty() && !group_readable(v) => return None,
            "Group" => group = v.to_owned(),
            // systemd splits this list on white space and does not unquote it.
            "SupplementaryGroups" if v.is_empty() => supplementary.clear(),
            "SupplementaryGroups" => {
                for name in v.split(SPACE).filter(|g| !g.is_empty()) {
                    if !group_readable(name) {
                        return None;
                    }
                    supplementary.push(name);
                }
            }
            "Environment" if v.is_empty() => variables.clear(),
            "Environment" => variables.extend(forgejo_variables(v)?),
            // Variables from elsewhere and helper commands, which a prefix
            // can run as root, are not part of the reviewed launch.
            key @ ("EnvironmentFile" | "PassEnvironment" | "ExecCondition" | "ExecStartPre"
            | "ExecStartPost" | "ExecReload" | "ExecReloadPost" | "ExecStop"
            | "ExecStopPost") => {
                if v.is_empty() {
                    refused.remove(key);
                } else {
                    refused.insert(key);
                }
            }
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
    // The reviewed launch uses a static service account. DynamicUser
    // implies additional mounts and overrides even explicit PrivateTmp=no.
    if sandbox.dynamic_user {
        return None;
    }
    // Without a Group the service has its user's own group.
    let groups = Some(group.as_str()).filter(|g| !g.is_empty());
    if !refused.is_empty() || !groups.into_iter().chain(supplementary).all(name_ok) {
        return None;
    }
    for (key, entries) in managed {
        if entries.is_empty() {
            continue;
        }
        let base = match key {
            "StateDirectory" => "/var/lib",
            "RuntimeDirectory" => "/run",
            "CacheDirectory" => "/var/cache",
            "LogsDirectory" => "/var/log",
            // ConfigurationDirectory has distinct ownership and mount rules.
            _ => return None,
        };
        sandbox.managed(base, &entries)?;
    }
    for dir in &sandbox.directories {
        if dir
            .ancestors()
            .skip(1)
            .any(|p| sandbox.directories.contains(p))
        {
            return None;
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
        sandbox,
        user,
        working,
        variables,
        words,
    })
}

/// Only the direct v2 launch can be compared offline. A wrapper or extra
/// work-path flag might select different settings despite a matching -c.
pub(super) fn reviewed_sandbox(
    unit: &str,
    binary: &str,
    run_user: &str,
    data_dir: &str,
    ini: &str,
) -> Option<Sandbox> {
    let Service {
        sandbox,
        user,
        working,
        variables,
        words,
    } = service(unit)?;
    let [program, verb, args @ ..] = words.as_slice() else {
        return None;
    };
    if user != run_user
        || sandbox.blocks_file(binary, Access::Execute)
        || sandbox.blocks(&working, Access::Write)
        || sandbox.blocks_file(ini, Access::Read)
        || program != binary
        || verb != "web"
        || working.trim_end_matches('/') != data_dir.trim_end_matches('/')
    {
        return None;
    }
    // These variables can replace the reviewed settings. v2's unit sets the
    // work path, which must then be the one that WorkingDirectory names.
    if !variables.iter().all(|(name, value)| {
        matches!(name.as_str(), "FORGEJO_WORK_DIR" | "GITEA_WORK_DIR")
            && value.trim_end_matches('/') == data_dir.trim_end_matches('/')
    }) {
        return None;
    }
    let direct = match args {
        [flag, _] => matches!(flag.as_str(), "--config" | "-c"),
        [flag] => flag.starts_with("--config=") || flag.starts_with("-c="),
        _ => false,
    };
    (direct && config_from_words(&words).as_deref() == Some(ini)).then_some(sandbox)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(unit: &str, binary: &str, user: &str, data: &str, ini: &str) -> bool {
        reviewed_sandbox(unit, binary, user, data, ini).is_some()
    }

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
    fn environment_groups_and_helper_commands_cannot_leave_the_reviewed_launch() {
        let unit = "[Service]\nUser=svc\nWorkingDirectory=/data\nExecStart=/x web -c=/a";
        let check = |extra: &str| {
            let text = format!("{unit}\n[Install]\n[Service]\n{extra}");
            matches(&text, "/x", "svc", "/data", "/a")
        };
        for (key, value) in [
            ("Environment", "FORGEJO_CUSTOM=/other"),
            ("Environment", "GITEA_CUSTOM=/other"),
            ("Environment", "FORGEJO_WORK_DIR=/other"),
            ("Environment", "FORGEJO_WORK_DIR="),
            ("Environment", "FORGEJO_WORK_DIR=/data/sub"),
            ("Environment", "FORGEJO_WORK_DIR=%h"),
            ("Environment", "GITEA_WORK_DIR=/data%i"),
            ("Environment", "FORGEJO_WORK_DIR=$HOME"),
            (
                "Environment",
                "FORGEJO_WORK_DIR=/data FORGEJO_WORK_DIR=/other",
            ),
            (
                "Environment",
                "FORGEJO_WORK_DIR=/other FORGEJO_WORK_DIR=/data",
            ),
            ("Environment", "GITEA_CUSTOM=/data"),
            ("Environment", "USER=svc GITEA_WORK_DIR=/other"),
            ("Environment", r#"A=b "GITEA_WORK_DIR=/a b""#),
            ("Environment", "'FORGEJO__server__ROOT_URL=x'"),
            ("Environment", "FORGEJO_CUSTOM="),
            ("Environment", r"\x46ORGEJO_CUSTOM=/other"),
            ("EnvironmentFile", "/etc/other"),
            ("EnvironmentFile", "-/etc/other"),
            ("PassEnvironment", "GITEA_CUSTOM"),
            ("ExecStartPre", "/bin/true"),
            ("ExecStartPre", "+/bin/true"),
            ("ExecStartPost", "!/bin/true"),
            ("ExecStartPost", "-+/bin/true"),
            ("ExecCondition", "/bin/true"),
            ("ExecCondition", "+/bin/true"),
            ("ExecReload", "/bin/kill -HUP $MAINPID"),
            ("ExecReload", "+/bin/true"),
            ("ExecReloadPost", "/bin/true"),
            ("ExecReloadPost", "!/bin/true"),
            ("ExecStop", "/bin/true"),
            ("ExecStop", "-+/bin/true"),
            ("ExecStopPost", "/bin/true"),
            ("ExecStopPost", "+/bin/true"),
            ("Group", "root"),
            ("Group", "0"),
            ("SupplementaryGroups", "root"),
            ("SupplementaryGroups", "git\t0"),
            ("SupplementaryGroups", "git root"),
        ] {
            let set = format!("{key}={value}");
            assert!(!check(&set), "{set}");
            // An empty assignment in a later drop-in clears the setting,
            // and one to another key does not.
            assert!(check(&format!("{set}\n[Service]\n{key} =")), "{set}");
            assert!(!check(&format!("{set}\nReadWritePaths=")), "{set}");
        }
        // These cannot be read, so a reset does not help.
        for value in ["%iCUSTOM=/other", "\"A=b", "WORD", "=x", r"A=\q"] {
            assert!(!check(&format!("Environment={value}\nEnvironment=")));
        }
        for name in [
            "00",
            "01",
            "65535",
            "4294967295",
            "4294967296",
            "%i",
            "two words",
            "\"git\"",
            "a/b",
            "a:b",
            "-1",
            ".",
        ] {
            for later in ["", "svc"] {
                assert!(!check(&format!("Group={name}\nGroup={later}")), "{name}");
            }
            let name = name.replace(' ', "/");
            assert!(!check(&format!(
                "SupplementaryGroups=git {name}\nSupplementaryGroups="
            )));
        }
        for allowed in [
            "Environment=USER=svc HOME=/data \"NOTE=a b\" 'X=GITEA_CUSTOM=y' DIR=%t",
            "Environment=A=b\nEnvironment=MY_FORGEJO_CUSTOM=c",
            // As v2 renders them, and as one line.
            "Environment=\"HOME=/data\"\nEnvironment=\"USER=svc\"\nEnvironment=\"FORGEJO_WORK_DIR=/data\"",
            "Environment=USER=svc HOME=/data FORGEJO_WORK_DIR=/data/ GITEA_WORK_DIR=/data",
            "Group=svc\nSupplementaryGroups=git  mail\nSupplementaryGroups=1001",
            "Group=root\n[Service]\nGroup=svc",
        ] {
            assert!(check(allowed), "{allowed}");
        }
        assert!(!check("SupplementaryGroups=root\nSupplementaryGroups=git"));
        assert!(!check("Group=svc\nGroup=root"));
        assert!(!check(
            "Environment=GITEA_WORK_DIR=/data\nEnvironment=GITEA_WORK_DIR=/other"
        ));
    }

    #[test]
    fn drop_in_headers_and_non_ascii_spaces_cannot_hide_drift() {
        let unit =
            "[Service]\nUser=svc\nWorkingDirectory=/data\nExecStart=/x web -c=/a\n[Install]\n";
        let check = |text: &str| matches(text, "/x", "svc", "/data", "/a");
        assert!(check(&format!("\u{feff}{unit}")));
        assert!(!check(&format!(
            "{unit}\u{feff}[Service]\nWorkingDirectory=/other"
        )));
        assert!(!check(&unit.replace("/x web", "/x\u{a0}web")));
        assert!(!check(&unit.replace(" -c=", "\u{2003}-c=")));
        assert!(!check(&unit.replace("User=", "User\u{a0}=")));
        assert!(check(&unit.replace("/x web", "/x\tweb")));
    }

    #[test]
    fn malformed_lines_in_any_section_cannot_hide_a_drop_in() {
        let unit = "[Unit]\nDescription=x\n[Service]\nUser=svc\nWorkingDirectory=/data\nExecStart=/x web -c=/a\n";
        let check = |text: &str| matches(text, "/x", "svc", "/data", "/a");
        for section in ["[Unit]", "[Install]", "[X-Note]"] {
            let before = format!("{unit}{section}\nA=b\n");
            assert!(check(&format!("{before}[Service] \t\nUser=svc")));
            for header in [
                "[Service] # drop-in",
                "[Service] ; drop-in",
                "[Service] # a=b",
                "[Service a=b",
                "[Service",
                "[Service]]",
                "[[Service]",
                "[a][b]",
                "[]",
                "[X\"Note\"]",
                "[X'Note]",
                "[X\u{1}Note]",
                "[X\tNote]",
                "[X\u{7f}Note]",
                "[X\\x20Note]",
                "[",
            ] {
                assert!(!check(&format!("{before}{header}")), "{header}");
                for hidden in ["User=other", "WorkingDirectory=/other", "ReadWritePaths=/o"] {
                    assert!(!check(&format!("{before}{header}\n{hidden}")), "{header}");
                }
            }
            for line in ["Service]", "WantedBy", "= value", "=", "\u{a0}"] {
                assert!(!check(&format!("{before}{line}\n")), "{section} {line}");
            }
        }
        assert!(!check(&format!("word\n{unit}")));
        assert!(check(&format!("# word\n\n; [note\n{unit}")));
    }

    #[test]
    fn effective_sandbox_must_leave_the_reviewed_paths_visible() {
        let check = |options: &str, bin: &str, data: &str, ini: &str| {
            let unit = format!(
                "[Service]\nUser=svc\nWorkingDirectory={data}\nExecStart={bin} web -c={ini}\n{options}"
            );
            matches(&unit, bin, "svc", data, ini)
        };
        let normal = "PrivateTmp=true\nProtectHome=true";
        assert!(check(
            normal,
            "/opt/example/forge",
            "/var/lib/forgejo",
            "/etc/forge.ini"
        ));
        assert!(check(
            normal,
            "/tmp-tools/bin",
            "/var/tmp-data",
            "/homebrew/forge.ini"
        ));
        for (directive, root) in [
            ("PrivateTmp=yes", "/var/tmp"),
            ("PrivateTmp=disconnected", "/tmp"),
            ("ProtectHome=tmpfs", "/home"),
            ("ProtectHome=YES", "/root"),
            ("ProtectHome=1", "/run/user"),
        ] {
            let path = format!("{root}/example");
            let late = format!("[Service]\n{directive}");
            assert!(!check(&late, &path, "/data", "/ini"));
            assert!(!check(&late, "/x", &path, "/ini"));
            assert!(!check(&late, "/x", "/data", &path));
            let off = format!("{late}\n[Service]\nProtectHome=off\nPrivateTmp=no");
            assert!(check(&off, &path, &path, &path));
        }
        assert!(!check(
            "ProtectHome=read-only",
            "/x",
            "/home/example",
            "/ini"
        ));
        assert!(check(
            "ProtectHome=read-only",
            "/home/example/bin",
            "/data",
            "/ini"
        ));
    }

    #[test]
    fn a_continuation_cannot_swallow_a_drop_in_header() {
        let unit = "[Service]\nUser=svc\nWorkingDirectory=/data\nExecStart=/x web -c=/a\n[Install]\nWantedBy=example.target \\\n";
        for header in ["[Service]", "  [Service]", "[Unit]\n[Service]"] {
            let combined = format!("{unit}{header}\nWorkingDirectory=/other");
            assert!(!matches(&combined, "/x", "svc", "/data", "/a"));
        }
        assert!(matches(
            &format!("{unit}other.target"),
            "/x",
            "svc",
            "/data",
            "/a"
        ));
    }

    #[test]
    fn only_static_service_users_can_be_checked() {
        for data in ["/var/tmp/example", "/home/example", "/srv/example"] {
            let unit = format!(
                "[Service]\nUser=svc\nWorkingDirectory={data}\nExecStart=/x web -c=/a\nDynamicUser=yes\nPrivateTmp=no"
            );
            assert!(!matches(&unit, "/x", "svc", data, "/a"));
            assert!(matches(
                &format!("{unit}\n[Service]\nDynamicUser=no"),
                "/x",
                "svc",
                data,
                "/a"
            ));
        }
    }

    #[test]
    fn managed_directories_follow_their_own_resets_and_read_only_flags() {
        let unit = "[Service]\nUser=svc\nWorkingDirectory=/data\nExecStart=/run/forge web -c=/var/lib/config\n";
        for conflict in ["RuntimeDirectory=forge", "StateDirectory=config/child"] {
            assert!(!matches(
                &format!("{unit}{conflict}"),
                "/run/forge",
                "svc",
                "/data",
                "/var/lib/config"
            ));
        }
        for (kind, base) in [
            ("StateDirectory", "/var/lib"),
            ("CacheDirectory", "/var/cache"),
            ("LogsDirectory", "/var/log"),
            ("RuntimeDirectory", "/run"),
        ] {
            let data = format!("{base}/forge");
            let check = |extra: &str| {
                let unit = format!(
                    "[Service]\nUser=svc\nWorkingDirectory={data}\nExecStart=/x web -c=/ini\nProtectSystem=strict\n{extra}"
                );
                matches(&unit, "/x", "svc", &data, "/ini")
            };
            let grant = format!("{kind}=other forge\nReadWritePaths=");
            assert!(check(&grant));
            assert!(!check(&format!("{grant}\n[Service]\n{kind}=")));
            let ro = format!("ReadWritePaths={data}\n{kind}=forge::ro");
            assert!(!check(&ro));
            assert!(check(&format!("{ro}\n[Service]\n{kind}=")));
            for unresolved in [
                "forge:alias",
                "%i",
                "forge::rw",
                "../forge",
                "forge forge/sub",
            ] {
                assert!(!check(&format!(
                    "ReadWritePaths={data}\n{kind}={unresolved}"
                )));
            }
        }
    }

    #[test]
    fn sqlite_needs_its_file_and_room_for_journals() {
        let work = "/var/lib/forge";
        let check = |db: &str, extra: &str| {
            let unit = format!(
                "[Service]\nExecStart=/x\nProtectSystem=strict\nStateDirectory=forge\n{extra}"
            );
            service(&unit).unwrap().sandbox.sqlite_writable(work, db)
        };
        for db in [
            "data/site.db",
            "/var/lib/forge/data/site.db",
            "./data//site.db",
        ] {
            assert!(check(db, "ReadOnlyPaths=/var/lib/forge/data-old"));
            for blocked in [
                "data",
                "data/site.db",
                "data/site.db-shm",
                "data/site.db-wal",
                "data/site.db-journal",
            ] {
                assert!(!check(db, &format!("ReadOnlyPaths={work}/{blocked}")));
                assert!(!check(db, &format!("InaccessiblePaths={work}/{blocked}")));
            }
        }
        assert!(!check("/srv/db/site.db", "ReadWritePaths=/srv/db/site.db"));
        assert!(check("/srv/db/site.db", "ReadWritePaths=/srv/db"));
        for uri in [
            "data%2fsite.db",
            "/var/lib/forge/data/%00site.db",
            "//localhost/var/lib/forge/data/site.db",
            "///var/lib/forge/data/site.db",
            "file:data/site.db",
            "FILE:data/site.db",
            "File:/var/lib/forge/data/site.db",
            "fILe:",
        ] {
            assert!(!check(uri, ""), "{uri}");
        }
        for plain in ["file", "filé:db", "data/file:db"] {
            assert!(check(plain, ""), "{plain}");
        }
    }

    #[test]
    fn system_protection_requires_an_effective_data_grant() {
        let check = |data: &str, options: &str| {
            let unit = format!(
                "[Service]\nUser=svc\nWorkingDirectory={data}\nExecStart=/usr/bin/forge web -c=/etc/app.ini\n{options}"
            );
            matches(&unit, "/usr/bin/forge", "svc", data, "/etc/app.ini")
        };
        let strict = "ProtectSystem=strict\nReadWritePaths=/var/lib/forgejo";
        let work = "/var/lib/forgejo";
        assert!(check(work, strict));
        assert!(check(
            work,
            "ProtectSystem=strict\nReadWriteDirectories=/var/lib"
        ));
        for change in [
            "ReadWritePaths=",
            "ReadWriteDirectories=\nReadWritePaths=/var/lib/forgejo/data",
            "ReadOnlyDirectories=/var/lib/forgejo",
            "ProtectSystem=unknown",
        ] {
            assert!(
                !check(work, &format!("{strict}\n[Service]\n{change}")),
                "{change}"
            );
        }
        for data in ["/usr/local/data", "/boot/data", "/efi/data"] {
            assert!(!check(data, "ProtectSystem=on"));
            assert!(!check(data, "ProtectSystem=full"));
            assert!(check(
                data,
                "ProtectSystem=yes\n[Service]\nProtectSystem=off"
            ));
        }
        assert!(check("/etc/data", "ProtectSystem=yes"));
        assert!(!check("/etc/data", "ProtectSystem=full"));
        assert!(check(
            "/etc/data",
            "ProtectSystem=full\nReadWritePaths=/etc/data"
        ));
        assert!(check("/etc-data", "ProtectSystem=full"));
        assert!(check("/home/data", "ProtectSystem=strict"));
        assert!(!check(
            "/home/data",
            "ProtectSystem=strict\nProtectHome=read-only"
        ));
    }

    #[test]
    fn inaccessible_and_execution_mounts_apply_to_their_targets() {
        let check = |options: &str| {
            let unit = format!(
                "[Service]\nUser=svc\nWorkingDirectory=/data\nExecStart=/opt/bin/forge web -c=/etc/app.ini\n{options}"
            );
            matches(&unit, "/opt/bin/forge", "svc", "/data", "/etc/app.ini")
        };
        for key in ["InaccessiblePaths", "InaccessibleDirectories"] {
            for path in ["/opt", "/data", "/etc/app.ini"] {
                let hidden = format!("{key}=/else\n[Service]\n{key}={path}");
                assert!(!check(&hidden));
                assert!(check(&format!("{hidden}\nInaccessiblePaths=")));
            }
        }
        assert!(!check("NoExecPaths=/opt/bin/forge"));
        assert!(!check("NoExecPaths=/opt\nExecPaths=/opt/bin/other"));
        assert!(check("NoExecPaths=/opt\nExecPaths=/opt/bin"));
        assert!(!check(
            "NoExecPaths=/opt\nExecPaths=/opt/bin\n[Service]\nExecPaths="
        ));
        assert!(check("NoExecPaths=/opt\nNoExecPaths="));
        assert!(check("NoExecPaths=/data /etc /opt/bin2"));
    }

    #[test]
    fn writable_mounts_below_read_only_homes_follow_resets_and_specificity() {
        let check = |extra: &str| {
            let data = "/home/example/data";
            let unit = format!(
                "[Service]\nUser=svc\nWorkingDirectory={data}\nExecStart=/x web -c=/a\nProtectHome=read-only\n{extra}"
            );
            matches(&unit, "/x", "svc", data, "/a")
        };
        let grant = "ReadWritePaths=/home/example/data";
        assert!(check(grant));
        assert!(check(
            "ReadWritePaths=/else /home/example\n[Service]\nReadWritePaths=/another"
        ));
        assert!(check(&format!("{grant}\nReadOnlyPaths=/home/example")));
        for other in [
            "ReadWritePaths=/home",
            "ReadWritePaths=/home/example/database",
            "ReadWritePaths=/home/example/data/child",
            "ReadWritePaths=%h/data",
            r"ReadWritePaths=/home/example\x2fdata",
        ] {
            assert!(!check(other));
        }
        for other in [
            "ReadWritePaths=",
            "ReadOnlyPaths=/home/example/data",
            "ProtectHome=yes",
            "ProtectHome=tmpfs",
        ] {
            assert!(!check(&format!("{grant}\n[Service]\n{other}")));
        }
        assert!(check(&format!(
            "{grant}\nReadOnlyPaths=/home/example/data\nReadOnlyPaths="
        )));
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
