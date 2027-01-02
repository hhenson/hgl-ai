//! What the text of a command shows that it runs, through shells and wrappers.

use super::shell::{self, Call, Unreadable};
use super::{Shell, in_set, rows, scripts};
use std::collections::HashSet;

#[derive(Debug, Default)]
pub(super) struct Seen {
    pub tests: bool,
    /// Cargo, for something else than a test run.
    pub cargo: bool,
    /// A listed script.
    pub script: bool,
    /// A shell goes on before one of its commands ends.
    pub background: bool,
    /// A program that the list does not have gets a file that `find` found.
    found: bool,
    /// The words looked at so far.
    words: usize,
    /// The words of this command that the shell can make several words of.
    split: HashSet<String>,
    /// The text of this command is an argument in which a shell has expanded something. The
    /// value can hold quotes, so those around it show nothing.
    within: bool,
    /// The same for a text in an argument of this command.
    expands: bool,
}

/// Stands for `{}` in a command of `find`, the path of a file that the text does not show.
/// No command can hold this character.
const FOUND: &str = "\0";

/// Ends a word with an expansion or a pattern that stays one word, as a quoted `"$x"` or
/// `'[ab]'`.
const WHOLE: char = '\u{1}';

/// How many shells and wrappers can hold one another, as in `env sh -c 'timeout 5 …'`.
const DEPTH: usize = 16;
/// Words are counted again at each depth.
const WORDS: usize = 4096;
/// Nothing that is read here makes the text longer, so this bounds each depth too.
const BYTES: usize = 64 * 1024;

pub(super) fn look(run: &str, shell: Shell) -> Result<(Vec<Call>, Seen), Unreadable> {
    if run.len() > BYTES || run.contains([WHOLE, '\0']) {
        return Err(Unreadable);
    }
    let calls = shell::read_as(run, shell)?;
    let mut seen = Seen::default();
    for call in &calls {
        seen.call(call, DEPTH)?;
    }
    Ok((calls, seen))
}

impl Seen {
    fn call(&mut self, call: &Call, depth: usize) -> Result<(), Unreadable> {
        let split = std::mem::replace(&mut self.split, call.split.clone());
        let (within, expands) = (self.within, self.expands);
        self.within = expands;
        self.expands |= call.expands;
        self.background |= call.background;
        self.simple(call, depth)?;
        (self.split, self.within, self.expands) = (split, within, expands);
        Ok(())
    }

    /// The words, where each that stays one word ends with `WHOLE`, if it is expanded at all.
    fn marked(&self, words: &[String]) -> Vec<String> {
        let mark = |word: &String| {
            let several = self.split.contains(&word.replace(FOUND, "{}"))
                || self.within && word.contains('$');
            match is_expanded(word) && !several {
                true => format!("{word}{WHOLE}"),
                false => word.clone(),
            }
        };
        words.iter().map(mark).collect()
    }

    fn simple(&mut self, call: &Call, depth: usize) -> Result<(), Unreadable> {
        // The arguments of a shell, a function or `set` are not followed. They can be any
        // part of a command, unless it only takes data. `for` hands them on.
        let only_data = matches!(&call.words[..], [name, rest @ ..]
            if name != "for" && takes_data(name, rest));
        if call.positional && !only_data {
            return Err(Unreadable);
        }
        let command = after_prefix(&call.words);
        self.startup(&call.words[..call.words.len() - command.len()])?;
        self.command(command, depth)?;
        let data = |words: &[String]| matches!(words, [name, rest @ ..] if takes_data(name, rest));
        // The program can run what it reads.
        self.script |= call.inputs.iter().any(|file| is_script(file)) && !data(&call.words);
        Ok(())
    }

    fn text(&mut self, text: &str, depth: usize) -> Result<(), Unreadable> {
        self.text_as(text, depth, Shell::Sh)
    }

    fn text_as(&mut self, text: &str, depth: usize, shell: Shell) -> Result<(), Unreadable> {
        // The name of a file can hold any command.
        if text.contains(FOUND) {
            return Err(Unreadable);
        }
        for call in shell::read_as(text, shell)? {
            self.call(&call, depth)?;
        }
        Ok(())
    }

    /// A program and its arguments, as the system starts it. Only a shell and a few wrappers
    /// take assignments before it, so the caller leaves those out.
    fn command(&mut self, words: &[String], depth: usize) -> Result<(), Unreadable> {
        self.words += words.len();
        if self.words > WORDS {
            return Err(Unreadable);
        }
        let [program, arguments @ ..] = words else {
            return Ok(());
        };
        // A file that `find` found, or one below a directory that it found.
        if program.contains(FOUND) {
            return Err(Unreadable);
        }
        self.script |= is_script(program);
        if is_data(program, arguments) {
            return if holds_command(program, arguments) {
                Err(Unreadable)
            } else {
                Ok(())
            };
        }
        let mut unclear = rows("unclear").flat_map(|row| row.split(' '));
        if unclear.any(|name| is_program(program, name)) {
            return Err(Unreadable);
        }
        if is_partly_expanded(program) {
            return Err(Unreadable);
        }
        let shell = rows("shell").filter_map(|row| row.split_once(' '));
        if let Some((sort, _)) = shell
            .into_iter()
            .find(|(_, name)| is_program(program, name))
        {
            let depth = depth.checked_sub(1).ok_or(Unreadable)?;
            return self.shell(sort, arguments, depth);
        }
        if let Some(wrapper) = Wrapper::find(program, arguments) {
            let depth = depth.checked_sub(1).ok_or(Unreadable)?;
            return self.wrapper(&wrapper, &arguments[wrapper.action..], depth);
        }
        let mut finders = rows("exec").filter_map(|row| row.split_once(' '));
        if let Some((_, starts)) = finders.find(|(name, _)| is_program(program, name)) {
            let depth = depth.checked_sub(1).ok_or(Unreadable)?;
            return self.find(starts, arguments, depth);
        }
        if has_command("launch", program, arguments, Sight::Possible) {
            return Err(Unreadable);
        }
        let marked = self.marked(arguments);
        if runs_tests(program, &marked, false) {
            self.tests = true;
        } else if runs_tests(program, &marked, true) {
            return Err(Unreadable);
        } else if is_program(program, "cargo") {
            self.cargo = true;
        } else {
            let packages = has_command("packages", program, arguments, Sight::Certain);
            self.unknown(&without_versions(arguments, packages), packages, depth)?;
        }
        Ok(())
    }

    /// The program can be a wrapper that the list does not have. A listed script in its
    /// arguments counts, a whole Cargo or test command, and a shell with options. The name
    /// of a program that runs tests without arguments can be a command, as in `strace pytest`,
    /// or data, so it is unreadable unless the program itself installs
    /// `packages`. Nothing shows where its command starts or ends: a shell's name
    /// can be a value, as in `--entrypoint bash -e A=b`. So each word is looked at, also
    /// after the text of a shell.
    fn unknown(
        &mut self,
        arguments: &[String],
        packages: bool,
        depth: usize,
    ) -> Result<(), Unreadable> {
        self.quoted(arguments)?;
        // As in `export BASH_ENV=FILE`.
        self.startup(arguments)?;
        self.found |= arguments.iter().any(|word| word.contains(FOUND));
        let mut lone = false;
        for (at, word) in arguments.iter().enumerate() {
            let rest = &arguments[at + 1..];
            self.script |= is_script(word);
            // Also as in `--entrypoint=pytest`.
            let value = word.split_once('=').filter(|_| word.starts_with('-'));
            lone |= !packages && is_lone(value.map_or(word, |(_, value)| value));
            let shell = rows("shell")
                .filter_map(|row| row.split_once(' '))
                .find(|(sort, name)| {
                    matches!(*sort, "sh" | "pwsh" | "cmd") && is_program(word, name)
                });
            if let Some((sort, _)) = shell
                && rest
                    .first()
                    .is_some_and(|word| word.starts_with(['-', '+', '/']) || word.contains(FOUND))
            {
                let depth = depth.checked_sub(1).ok_or(Unreadable)?;
                self.shell(sort, rest, depth)?;
            }
            if rest.is_empty() {
                continue;
            }
            if has_command("launch", word, rest, Sight::Possible) {
                return Err(Unreadable);
            }
            if !is_runner(word) {
                continue;
            }
            // The program can join its arguments to a text for a shell, as `ssh` does. That
            // expands them again, so the quotes here show nothing.
            if runs_tests(word, rest, false) {
                self.tests |= !is_lone(word);
            } else if runs_tests(word, rest, true) {
                return Err(Unreadable);
            } else if is_program(word, "cargo") {
                let next = unescaped(&rest[0]);
                let action = |row: &str| row.split(' ').next() == Some(&next);
                self.cargo |= rows("cargo").any(action);
            }
        }
        // A test run that is certain is the better reason.
        if lone && !self.tests {
            return Err(Unreadable);
        }
        Ok(())
    }

    /// An argument with a space, a quote or another sign of a shell can be a text that the
    /// program runs, as in `entr 'cargo test'` or `awk 'BEGIN { system("cargo test") }'`. Its
    /// language is not known, so a Cargo or test command and a listed script count anywhere
    /// in it.
    fn quoted(&mut self, arguments: &[String]) -> Result<(), Unreadable> {
        let is_text = |c: char| c.is_whitespace() || "\"'`(,;|&<>".contains(c);
        for text in arguments.iter().filter(|word| word.contains(is_text)) {
            let before = self.words;
            // Each sign can part two words, as in `["cargo","test"]`.
            self.scan(text, "._-+$")?;
            // A shell takes quotes and escapes out of a word, as in `te\st`, and expands it.
            let joined = text.replace("\\\n", "");
            let joined = joined.replace(['\\', '\'', '"', '^', '`'], "");
            if joined == *text && !text.contains(['*', '?', '[', ']', '{', '}']) {
                continue;
            }
            // These are the same words, read in another way, so the longer reading counts.
            let parted = std::mem::replace(&mut self.words, before);
            self.scan(&joined, "._-+$*?[]{}")?;
            self.words = self.words.max(parted);
        }
        Ok(())
    }

    /// Look at each word of a text. A word has letters, digits and the `signs`.
    fn scan(&mut self, text: &str, signs: &str) -> Result<(), Unreadable> {
        for part in text.split([';', '|', '&', '\n']) {
            let words: Vec<_> = part
                .split(|c: char| !(c.is_alphanumeric() || signs.contains(c)))
                .filter(|word| !word.is_empty())
                .map(str::to_owned)
                .collect();
            self.words += words.len();
            if self.words > WORDS {
                return Err(Unreadable);
            }
            for (at, word) in words.iter().enumerate() {
                let rest = &words[at + 1..];
                self.script |= is_script(word);
                if !is_runner(word) {
                    continue;
                }
                if runs_tests(word, rest, false) {
                    self.tests = true;
                    continue;
                }
                // `--no-run` can be in a comment of the text, or of another command.
                let flags = || rows("tests").filter_map(|row| row.split(' ').next());
                let bare: Vec<_> = rest
                    .iter()
                    .filter(|word| !flags().any(|flag| *word == flag))
                    .cloned()
                    .collect();
                if runs_tests(word, &bare, false) || runs_tests(word, rest, true) {
                    return Err(Unreadable);
                }
                if is_program(word, "cargo")
                    && let Some(next) = rest.first()
                {
                    self.cargo |= rows("cargo").any(|row| row.split(' ').next() == Some(next));
                }
            }
        }
        Ok(())
    }

    /// The text of `cmd /C TEXT`.
    fn cmd(&mut self, mut arguments: &[String], depth: usize) -> Result<(), Unreadable> {
        while let [word, rest @ ..] = arguments {
            // Git's shell on Windows needs `//C`.
            let option = word.strip_prefix('/').ok_or(Unreadable)?;
            let option = option.trim_start_matches('/');
            arguments = rest;
            if !option.starts_with(['c', 'C', 'k', 'K', 'r', 'R']) {
                // `/S/C` are two options.
                if option.is_empty() || option.contains('/') {
                    return Err(Unreadable);
                }
                continue;
            }
            let mut words = Vec::new();
            if !option[1..].is_empty() {
                words.push(&option[1..]);
            }
            words.extend(rest.iter().map(String::as_str));
            // Outer shell::read already stripped quotes from arguments, so joining
            // multi-word operands that hold whitespace or shell operators loses grouping.
            let special = |c: char| c.is_whitespace() || "\"&|<>".contains(c);
            if words.len() > 1 && words.iter().any(|word| word.chars().any(special)) {
                return Err(Unreadable);
            }
            let text = words.join(" ");
            // `cmd /C` strips an outer quote pair when the text begins with `"`.
            if text.trim_start().starts_with('"') {
                return Err(Unreadable);
            }
            // It has escapes, variables and comments of its own. Only a text that it reads
            // as a shell does is followed.
            let plain = |c: char| c.is_alphanumeric() || " \t-_./\\:\"=&|+<>".contains(c);
            if !text.chars().all(plain) {
                return Err(Unreadable);
            }
            for mut call in shell::read(&text)? {
                // Here `&` only parts two commands.
                call.background = false;
                let first = call.words.first().map(|word| folded(word));
                if matches!(first.as_deref(), Some("if" | "for")) {
                    return Err(Unreadable);
                }
                self.call(&call, depth)?;
            }
            return Ok(());
        }
        // It reads its commands from standard input.
        Err(Unreadable)
    }

    /// The commands of `find`: each from a word of its `exec` row to `;`, or to a `+`
    /// after `{}`. Its other words are data.
    fn find(&mut self, starts: &str, arguments: &[String], depth: usize) -> Result<(), Unreadable> {
        let is_option = |word: &String| unescaped(word).starts_with('-');
        let (values, pairs, flags) = (
            options_of("values", "find"),
            options_of("pairs", "find"),
            options_of("flags", "find"),
        );
        let (mut script, mut words) = (false, arguments);
        let mut scan = Vec::with_capacity(arguments.len());
        let found_before = std::mem::take(&mut self.found);
        while let [word, rest @ ..] = words {
            let option = unescaped(word);
            if !starts.split(' ').any(|start| option == start) {
                // The next words can be its operands, also where they look like a start.
                let operands = match &option[..] {
                    name if values.contains(&name) => 1,
                    name if pairs.contains(&name) => 2,
                    name if name.starts_with('-') && !flags.contains(&name) => {
                        if rest.first().is_some_and(is_option) {
                            return Err(Unreadable);
                        }
                        0
                    }
                    _ => 0,
                };
                let (operands, rest) = rest.split_at(operands.min(rest.len()));
                script |= is_script(word) || operands.iter().any(|word| is_script(word));
                scan.push(word.clone());
                scan.extend(operands.iter().filter(|word| !is_script(word)).cloned());
                words = rest;
                continue;
            }
            let ends = |at: &usize| {
                rest[*at] == ";" || rest[*at] == "+" && *at > 0 && rest[*at - 1] == "{}"
            };
            let end = (0..rest.len()).find(ends).ok_or(Unreadable)?;
            let command: Vec<_> = rest[..end]
                .iter()
                .map(|word| word.replace("{}", FOUND))
                .collect();
            self.command(&command, depth)?;
            scan.push(word.clone());
            scan.extend_from_slice(&rest[..=end]);
            words = &rest[end + 1..];
        }
        // A program that the list does not have can run a listed script that it gets.
        self.script |= script && self.found;
        self.found |= found_before;
        // An expansion can be a start or an end. A text for a shell has spaces. The last
        // path before the first option after it can be neither.
        let can_split = |word: &String| {
            let word = word.replace("{}", "");
            word.starts_with('$') || word.contains(['$', '{']) && !word.contains([' ', '\n'])
        };
        // Options such as `-L` precede the paths.
        let leads = |word: &&String| {
            let word = unescaped(word);
            word == "--" || word.starts_with("-O") || word.len() == 2 && flags.contains(&&word[..])
        };
        let first = arguments.iter().take_while(leads).count();
        let option = arguments[first..].iter().position(is_option);
        let option = option.map(|at| first + at);
        let mut others = arguments.iter().enumerate();
        if others.any(|(at, word)| Some(at + 1) != option && can_split(word)) {
            self.unknown(&scan, false, depth)?;
        }
        Ok(())
    }

    fn wrapper(
        &mut self,
        wrapper: &Wrapper,
        arguments: &[String],
        depth: usize,
    ) -> Result<(), Unreadable> {
        if wrapper.operands == "--" {
            let at = arguments.iter().position(|word| word == "--");
            return self.command(&arguments[at.ok_or(Unreadable)? + 1..], depth);
        }
        let mut options = Options::read(wrapper.name, arguments)?;
        if let Some((_, text)) = options.stop {
            // `env -S` splits one word into its own arguments.
            let (text, rest) = match (text, options.rest) {
                (Some(text), rest) => (text, rest),
                (None, [text, rest @ ..]) => (text.clone(), rest),
                (None, []) => return Err(Unreadable),
            };
            let mut words = vec![wrapper.name.to_owned()];
            // It has quotes, escapes, variables and comments of its own, which differ
            // from those of a shell. Only a text without any is split.
            let plain = |c: char| c.is_ascii_alphanumeric() || " \t\n-_./=+:,@%".contains(c);
            if !text.chars().all(plain) {
                return Err(Unreadable);
            }
            words.extend(text.split_ascii_whitespace().map(str::to_owned));
            words.extend_from_slice(rest);
            return self.command(&words, depth);
        }
        // After `--` such a word is the program.
        if in_set("assigns-among", wrapper.name) {
            let programs = options_of("assigns-not", wrapper.name);
            while !options.ended
                && let [word, rest @ ..] = options.rest
                && word.contains('=')
            {
                // An expansion and a found path can start with any character.
                let open = word.starts_with(['$', '~', '*', '?', '[', '{']);
                if !programs.is_empty() && (open || word.starts_with(FOUND)) {
                    return Err(Unreadable);
                }
                if programs.iter().any(|start| word.starts_with(start)) {
                    break;
                }
                self.startup(std::slice::from_ref(word))?;
                options = Options::read(wrapper.name, rest)?;
            }
        }
        let operands = wrapper.operands.parse().map_err(|_| Unreadable)?;
        let mut command = options.rest.get(operands..).unwrap_or_default();
        // `flock FILE -c TEXT` gives the text to a shell.
        if wrapper.name == "flock"
            && let [flag, rest @ ..] = command
            && unescaped(flag).starts_with('-')
        {
            return match rest {
                [text] if matches!(&unescaped(flag)[..], "-c" | "--command") => {
                    self.text(text, depth)
                }
                _ => Err(Unreadable),
            };
        }
        if in_set("assigns", wrapper.name) {
            while let [word, rest @ ..] = command
                && word.contains('=')
            {
                self.startup(std::slice::from_ref(word))?;
                command = rest;
            }
        }
        if wrapper.name == "time" {
            // A shell takes `a=b/c` after its keyword `time` as an assignment, and the
            // program `time` runs it. So it is read both ways.
            let rest = after_prefix(command);
            self.startup(&command[..command.len() - rest.len()])?;
            let is_path = |word: &String| word.contains('/') || word.contains(FOUND);
            if rest.len() < command.len() && command.first().is_some_and(is_path) {
                self.command(command, depth)?;
            }
            command = rest;
        }
        // `xargs` adds arguments that the text does not show. They can name a subcommand, a
        // target or a whole command, unless the program only takes data.
        let data = || matches!(command, [name, rest @ ..] if takes_data(name, rest));
        if wrapper.name == "xargs" && !command.is_empty() && !data() {
            return Err(Unreadable);
        }
        self.command(command, depth)
    }

    fn shell(&mut self, sort: &str, arguments: &[String], depth: usize) -> Result<(), Unreadable> {
        match sort {
            "eval" => self.text(&arguments.join(" "), depth),
            "pwsh-eval" => self.text_as(&arguments.join(" "), depth, Shell::PowerShell),
            "cmd" => self.cmd(arguments, depth),
            "watch" => {
                let options = Options::read(sort, arguments)?;
                if options.rest.is_empty() {
                    return Err(Unreadable);
                }
                let direct = |one: &String| matches!(&one[..], "-x" | "--exec");
                if options.seen.iter().any(direct) {
                    self.command(options.rest, depth)
                } else {
                    self.text(&options.rest.join(" "), depth)
                }
            }
            // It runs the text later. `-` resets, and the options only print. After `--` a
            // text can start with a dash.
            "trap" => match arguments {
                [] => Ok(()),
                [word, ..] if matches!(&word[..], "-" | "-p" | "-l" | "-P") => Ok(()),
                [end, rest @ ..] if end == "--" => match rest {
                    [text, ..] if text != "-" => self.text(text, depth),
                    _ => Ok(()),
                },
                [word, ..] if unescaped(word).starts_with('-') => Err(Unreadable),
                [text, ..] => self.text(text, depth),
            },
            // An alias can stand for any part of a later command.
            "alias" if arguments.iter().any(|word| word.contains('=')) => Err(Unreadable),
            "alias" => Ok(()),
            "source" => match arguments.iter().find(|word| *word != "--") {
                Some(file) => self.file(file),
                None => Ok(()),
            },
            "pwsh" => {
                let options = Options::read(sort, arguments)?;
                let rest = options.rest;
                // Without one of these it reads its commands from standard input.
                let first = rest.first().filter(|word| *word != "-").ok_or(Unreadable)?;
                let name = options.stop.as_ref().map(|(name, _)| &name[..]);
                if !matches!(name, Some("-c" | "-command")) {
                    self.file(first)?;
                }
                if !matches!(name, Some("-f" | "-file")) {
                    self.text_as(&rest.join(" "), depth, Shell::PowerShell)?;
                }
                Ok(())
            }
            _ => {
                let options = Options::read(sort, arguments)?;
                let has = |flag: &str| options.seen.iter().any(|one| one == flag);
                // With `-s` or nothing it reads its commands from standard input.
                let first = options.rest.first().ok_or(Unreadable)?;
                if has("-c") {
                    self.text(first, depth)
                } else if has("-s") {
                    Err(Unreadable)
                } else {
                    self.file(first)
                }
            }
        }
    }

    /// The files of variables such as `BASH_ENV`, where the words can be assignments.
    fn startup(&mut self, words: &[String]) -> Result<(), Unreadable> {
        for word in words {
            if let Some((name, file)) = unescaped(word).split_once('=')
                && in_set("startup", name.trim_end_matches('+'))
            {
                // The shell expands the value when it starts, also where quotes kept it, and
                // that can run a command.
                if file.contains(['$', '`']) {
                    return Err(Unreadable);
                }
                self.file(file)?;
            }
        }
        Ok(())
    }

    /// A file that a shell runs.
    fn file(&mut self, file: &str) -> Result<(), Unreadable> {
        // A descriptor gives commands that the text does not show. A name that the shell
        // expands can be that of a listed script.
        let name = file.rsplit('/').next().unwrap_or(file);
        if is_expanded(name)
            || file.contains(FOUND)
            || file.starts_with("/dev/")
            || file.starts_with("/proc/")
        {
            return Err(Unreadable);
        }
        self.script |= is_script(file);
        Ok(())
    }
}

/// A row `wrapper PROGRAM OPERANDS WORDS` that has the command.
struct Wrapper {
    name: &'static str,
    operands: &'static str,
    /// How many words its action has.
    action: usize,
}

impl Wrapper {
    fn find(program: &str, arguments: &[String]) -> Option<Self> {
        rows("wrapper").find_map(|row| {
            let mut row = row.split(' ');
            let (name, operands) = (row.next()?, row.next()?);
            let action: Vec<_> = row.collect();
            let same = arguments.len() >= action.len()
                && arguments
                    .iter()
                    .zip(&action)
                    .all(|(a, b)| unescaped(a) == *b);
            (same && is_program(program, name)).then_some(Self {
                name,
                operands,
                action: action.len(),
            })
        })
    }
}

/// The options before the operands of a wrapper or shell.
struct Options<'a> {
    seen: Vec<String>,
    /// The option of a `stop` row that ended the options, and its attached text.
    stop: Option<(String, Option<String>)>,
    /// They ended with `--`.
    ended: bool,
    rest: &'a [String],
}

impl<'a> Options<'a> {
    /// Read them by the rows `values`, `flags` and `stop` of the program. An option that
    /// no row has can take the next word or not, so it makes the command unreadable.
    fn read(program: &str, mut words: &'a [String]) -> Result<Self, Unreadable> {
        let (values, flags, stops) = (
            options_of("values", program),
            options_of("flags", program),
            options_of("stop", program),
        );
        let optional = options_of("optional", program);
        let (posix, powershell) = (program == "sh", program == "pwsh");
        let mut seen = Vec::new();
        let mut stop = None;
        let mut ended = false;
        'words: while let [raw, rest @ ..] = words {
            let word = if powershell {
                raw.to_ascii_lowercase()
            } else {
                unescaped(raw)
            };
            // `env -S` gives a backslash in its text a meaning of its own.
            let attached_text = |text: &str| {
                let readable = !raw.contains('\\');
                readable.then(|| text.to_owned()).ok_or(Unreadable)
            };
            if word == "--" {
                words = rest;
                ended = true;
                break;
            }
            if flags.contains(&&word[..]) {
                words = rest;
                seen.push(word);
                continue;
            }
            if word == "-" || !(word.starts_with('-') || posix && word.starts_with('+')) {
                break;
            }
            words = rest;
            if values.contains(&&word[..]) {
                words = words.get(1..).ok_or(Unreadable)?;
                continue;
            }
            if stops.contains(&&word[..]) {
                stop = Some((word, None));
                break;
            }
            if word.starts_with("--") {
                let (name, value) = word.split_once('=').ok_or(Unreadable)?;
                if stops.contains(&name) {
                    stop = Some((name.to_owned(), Some(attached_text(value)?)));
                    break;
                }
                if !values.contains(&name) {
                    return Err(Unreadable);
                }
                continue;
            }
            if powershell {
                return Err(Unreadable);
            }
            // Short options in one word, the last perhaps with its value.
            for (at, c) in word.char_indices().skip(1) {
                let option = format!("{}{c}", &word[..1]);
                let attached = &word[at + c.len_utf8()..];
                if values.contains(&&option[..]) {
                    if posix {
                        // A shell takes the next word, and reads on in this one.
                        words = words.get(1..).ok_or(Unreadable)?;
                        continue;
                    }
                    if attached.is_empty() {
                        words = words.get(1..).ok_or(Unreadable)?;
                    }
                    break;
                }
                if optional.contains(&&option[..]) {
                    seen.push(option);
                    break;
                }
                if stops.contains(&&option[..]) {
                    let text = match attached {
                        "" => None,
                        text => Some(attached_text(text)?),
                    };
                    stop = Some((option, text));
                    break 'words;
                }
                if !(flags.contains(&&option[..]) || posix && c.is_ascii_alphabetic()) {
                    return Err(Unreadable);
                }
                seen.push(option);
            }
        }
        Ok(Self {
            seen,
            stop,
            ended,
            rest: words,
        })
    }
}

fn options_of(sort: &str, program: &str) -> Vec<&'static str> {
    rows(sort)
        .filter_map(|row| row.split_once(' '))
        .filter(|(name, _)| is_program(program, name))
        .flat_map(|(_, options)| options.split(' '))
        .collect()
}

/// The words of a simple command of a shell from its program on.
fn after_prefix(mut words: &[String]) -> &[String] {
    loop {
        words = match words {
            [word, rest @ ..] if is_assignment(word) || in_set("keywords", word) => rest,
            // PowerShell.
            [name, is, rest @ ..] if name.starts_with('$') && is == "=" => rest,
            _ => return words,
        };
    }
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        let name = name.strip_suffix('+').unwrap_or(name);
        name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

fn is_script(word: &str) -> bool {
    // Windows leaves out dots and spaces at the end of a name.
    fn base(path: &str) -> &str {
        let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
        name.trim_end_matches(['.', ' '])
    }
    let is = |word: &str| scripts().any(|(_, path)| folds(base(word)).eq(folds(base(path))));
    is(word) || word.contains('\\') && is(&unescaped(word))
}

/// The word as `sh` reads it. The reader keeps a backslash before a letter.
fn unescaped(word: &str) -> String {
    word.replace('\\', "")
}

/// One form of the names that differ in case alone. Windows and macOS take each for the
/// same file.
pub(super) fn folded(word: &str) -> String {
    folds(word).collect()
}

fn folds(word: &str) -> impl Iterator<Item = char> {
    let upper = word.chars().flat_map(char::to_uppercase);
    upper.flat_map(char::to_lowercase)
}

/// The name of a program without its directory and the suffix that Windows adds.
fn program_name(word: &str) -> &str {
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
    let name = match name.trim_end_matches(['.', ' ']) {
        // The command `.` of a shell.
        "" => return name,
        trimmed => trimmed,
    };
    let suffixes = [".exe", ".cmd", ".bat", ".com"];
    let suffix = suffixes.iter().find(|suffix| {
        let at = name.len().checked_sub(suffix.len());
        at.and_then(|at| name.get(at..))
            .is_some_and(|end| end.eq_ignore_ascii_case(suffix))
    });
    &name[..name.len() - suffix.map_or(0, |suffix| suffix.len())]
}

fn is_program(word: &str, program: &str) -> bool {
    let is = |word: &str| {
        let name = program_name(word);
        folds(name).eq(program.chars()) || has_version(name, program)
    };
    // `$CARGO` and `${CARGO:-cargo}` are Cargo.
    is(word)
        || word.contains('\\') && is(&unescaped(word))
        || program == "cargo"
            && word.starts_with('$')
            && word.to_ascii_lowercase().contains(program)
}

/// Whether the name is that of the program and a version, as in `python3.14` or `python3-dbg`.
fn has_version(name: &str, program: &str) -> bool {
    let (Some(start), Some(version)) = (name.get(..program.len()), name.get(program.len()..))
    else {
        return false;
    };
    version.starts_with(|c: char| c.is_ascii_digit())
        && start.eq_ignore_ascii_case(program)
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
        && in_set("versions", program)
}

/// Whether the program is Cargo or can run tests.
fn is_runner(word: &str) -> bool {
    let named = |sort: &str, at: usize| {
        rows(sort).any(|row| {
            let program = row.split(' ').nth(at);
            program.is_some_and(|program| is_program(word, program))
        })
    };
    is_program(word, "cargo") || named("tests", 1) || named("target", 0)
}

/// Whether the program alone runs tests, so that its name can be plain data elsewhere.
fn is_lone(word: &str) -> bool {
    rows("tests").any(|row| {
        let mut row = row.split(' ').skip(1);
        row.next().is_some_and(|program| is_program(word, program)) && row.next().is_none()
    })
}

/// Whether a `data` row has the command.
fn is_data(program: &str, arguments: &[String]) -> bool {
    // `py\test` is `pytest` for `sh`. In `C:\a\git.exe` the backslashes part directories.
    if program.contains('\\') && is_runner(&unescaped(program)) {
        return false;
    }
    let arguments: Vec<_> = arguments.iter().map(|word| unescaped(word)).collect();
    rows("data").any(|row| {
        let mut row = row.split(' ');
        // `Echo` can be another program than `echo`.
        let named = row.next() == Some(program_name(program));
        let action: Vec<_> = row.collect();
        named && after_action(program, &arguments, &action, Sight::Certain).is_some()
    })
}

/// The arguments with a plain word for each version, where they are `packages`. Each word
/// keeps its place, so no two others become neighbours. Another program can give `pytest>7`
/// to a shell.
fn without_versions(arguments: &[String], packages: bool) -> Vec<String> {
    let is_version = |word: &str| {
        word.starts_with(|c: char| c.is_ascii_alphanumeric())
            && word.contains(['<', '>', '='])
            && word
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-+*[],<>=!~".contains(c))
    };
    let plain = |word: &String| match packages && is_version(word) {
        true => "package".to_owned(),
        false => word.clone(),
    };
    arguments.iter().map(plain).collect()
}

/// Whether a row `PROGRAM WORDS` of this sort has the command.
fn has_command(sort: &str, program: &str, arguments: &[String], sight: Sight) -> bool {
    let mut rows = rows(sort).map(|row| row.split(' ')).filter_map(|mut row| {
        let named = row.next().is_some_and(|name| is_program(program, name));
        named.then(|| row.collect::<Vec<_>>())
    });
    rows.any(|action| {
        let arguments: Vec<_> = arguments.iter().map(|word| unescaped(word)).collect();
        after_action(program, &arguments, &action, sight).is_some()
    })
}

/// Whether an argument of a `data` command can hold a command, as in `tar --to-command=X`.
fn holds_command(program: &str, arguments: &[String]) -> bool {
    let starts = options_of("holds", program);
    arguments.iter().enumerate().any(|(at, word)| {
        let word = unescaped(word);
        // The first argument of `tar` can be its options without a dash.
        let short = word.starts_with('-') && !word.starts_with("--")
            || at == 0 && !word.starts_with('-') && is_program(program, "tar");
        starts.iter().any(|start| {
            if start.len() == 1 {
                short && word.contains(start)
            } else {
                word.starts_with(start)
            }
        })
    })
}

/// Whether no argument of the command can be a command, also one that the text does not
/// show.
fn takes_data(program: &str, arguments: &[String]) -> bool {
    is_data(program, arguments) && options_of("holds", program).is_empty()
}

/// Whether the shell or `find` can make another word of it, or the shell several.
fn is_expanded(word: &str) -> bool {
    word.contains(['$', '*', '?', '[', '{', '}']) || word.contains(FOUND) || word.starts_with('@')
}

/// Whether the value of an option can be several words, so that a part of it can be another
/// option or a subcommand.
fn is_several(word: &str) -> bool {
    is_expanded(word) && !word.ends_with(WHOLE)
}

/// Whether the word is an option, whatever its value is, as `--config="$x"`.
fn is_option(word: &str) -> bool {
    !is_several(word)
        && word
            .split_once('=')
            .is_some_and(|(name, _)| name.starts_with('-') && !is_expanded(name))
}

/// Whether the text shows only a part of the program's name, as in `car$x` or `./pack.s[h]`.
/// A name that starts with a variable is the mark's to vouch for.
fn is_partly_expanded(program: &str) -> bool {
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    if name.starts_with('$') || matches!(name, "[" | "[[") {
        return false;
    }
    // The reader leaves `{}` for a block. It reads `{a,b}` as a block with `a,b`.
    is_expanded(&name.replace("{}", "")) && !name.starts_with('@') || name.contains(',')
}

/// Whether the command runs tests. With `expanded`, whether it does for some value of the
/// words that the shell expands, or for some meaning of an option that no row has. A word
/// without the mark `WHOLE` can be several.
fn runs_tests(program: &str, arguments: &[String], expanded: bool) -> bool {
    let sight = if expanded {
        Sight::Possible
    } else {
        Sight::Visible
    };
    if is_program(program, "cmake") {
        return cmake_tests(arguments).unwrap_or(expanded);
    }
    let raw = arguments;
    let arguments: Vec<_> = arguments.iter().map(|word| unescaped(word)).collect();
    let target = rows("target").any(|row| {
        row.split_once(' ').is_some_and(|(name, tests)| {
            let tests: Vec<_> = tests.split(' ').collect();
            is_program(program, name)
                && (targets(name, raw).any(|word| is_target_word(word, &tests, false))
                    || expanded && arguments.iter().any(|word| is_expanded(word)))
        })
    });
    target
        || rows("tests").any(|row| {
            let mut row = row.split(' ');
            let (Some(flag), Some(name)) = (row.next(), row.next()) else {
                return false;
            };
            if !is_program(program, name) {
                return false;
            }
            let arguments = match name {
                "go" => &arguments.iter().map(|word| go_option(word)).collect(),
                _ => &arguments,
            };
            let action: Vec<_> = row.collect();
            let Some(rest) = after_action(program, arguments, &action, sight) else {
                return false;
            };
            // An expansion can be the `--` too, and as the value of an option it can hold one
            // where it is several words. A value is no flag, as in `go test -run -c`.
            let hidden = arguments.iter().position(|word| is_several(word));
            let shown = match hidden.filter(|_| expanded) {
                Some(at) => &arguments[..at],
                None => &arguments[..],
            };
            let ends = options_of("ends", name);
            let mut options = targets(name, shown).take_while(|word| {
                let open = expanded && is_expanded(word) && !is_option(word);
                *word != "--" && !ends.contains(&&word[..]) && !open
            });
            // Where the action itself is not certain, the other pass has looked at `rest`.
            flag == "-"
                || !options.any(|word| word == flag)
                || !ends.is_empty() && !expanded && !is_own(name, rest, flag)
        })
}

/// Whether CMake builds a target that runs tests. `None` where a build has a form that the
/// `cmake-` rows do not have, or where the text does not show whether it is a build.
fn cmake_tests(arguments: &[String]) -> Option<bool> {
    let [mode, rest @ ..] = arguments else {
        return Some(false);
    };
    if is_expanded(mode) || arguments.iter().any(|word| is_several(word)) {
        return None;
    }
    if unescaped(mode) != "--build" {
        // A workflow can have a step that runs tests, and its preset is in a file.
        let builds = |word: &String| {
            let word = unescaped(word);
            word.starts_with("--build") || word.starts_with("--workflow")
        };
        return (!arguments.iter().any(builds)).then_some(false);
    }
    // `--preset` can stand for the directory. It names targets in a file.
    let [directory, rest @ ..] = rest else {
        return None;
    };
    if unescaped(directory).starts_with('-') {
        return None;
    }
    let (mut tests, mut words) = (false, rest);
    while let [raw, rest @ ..] = words {
        words = rest;
        let word = unescaped(raw);
        let (name, value) = match raw.split_once('=') {
            Some((name, value)) => (unescaped(name), Some(value)),
            None => (word.clone(), None),
        };
        if word == "--" {
            // The rest is for the build program.
            while let [raw, rest @ ..] = words {
                let word = unescaped(raw);
                words = match after_count("cmake-native", &word, rest) {
                    Some(rest) => rest,
                    None if is_cmake_test(raw)? => {
                        tests = true;
                        rest
                    }
                    None => return None,
                };
            }
        } else if in_set("cmake-targets", &name) {
            if let Some(value) = value {
                tests |= is_cmake_test(value)?;
                continue;
            }
            let count = rest
                .iter()
                .take_while(|word| !unescaped(word).starts_with('-'))
                .count();
            if count == 0 {
                return None;
            }
            for target in &rest[..count] {
                tests |= is_cmake_test(target)?;
            }
            words = &rest[count..];
        } else if in_set("cmake-values", &name) {
            if value.is_none() {
                words = rest.get(1..)?;
            }
        } else if !in_set("cmake-flags", &word) {
            words = after_count("cmake-jobs", &word, rest)?;
        }
    }
    Some(tests)
}

/// The words after an option of this row and its count, if any: `-j`, `-j8`, `-j=8` or
/// `-j 8`. `None` if the word is no such option.
fn after_count<'a>(sort: &str, word: &str, rest: &'a [String]) -> Option<&'a [String]> {
    let is_count = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    if in_set(sort, word) {
        return Some(match rest {
            [count, rest @ ..] if is_count(&unescaped(count)) => rest,
            _ => rest,
        });
    }
    let mut options = rows(sort).flat_map(|row| row.split(' '));
    let counted = options.any(|option| {
        let count = word.strip_prefix(option);
        count.is_some_and(|count| is_count(count.strip_prefix('=').unwrap_or(count)))
    });
    counted.then_some(rest)
}

/// Whether one of these targets, parted by `;`, runs tests. It can be that of a directory,
/// as in `sub/test` or `sub\test`, normalized as Ninja does, Makefile's `test/fast`, or
/// Ninja's `CMakeFiles/test.util`. `None` where the shell expands it.
fn is_cmake_test(targets: &str) -> Option<bool> {
    let tests = options_of("target", "cmake");
    (!is_expanded(targets)).then(|| {
        targets
            .split(';')
            .any(|target| is_target_word(target, &tests, true))
    })
}

/// Whether a single target path names one of `tests` after normalizing slashes, dots, `..`,
/// Makefile's `/fast` and Ninja's `.util`. Checks both Windows path separators (`\`) and
/// POSIX `sh` backslash escapes.
fn is_target_word(target: &str, tests: &[&str], ignore_case: bool) -> bool {
    let matches = |path: &str| {
        let norm = crate::command_path::resolve("", path);
        let has_fast = norm.to_ascii_lowercase().ends_with("/fast");
        let trimmed = if has_fast {
            &norm[..norm.len() - "/fast".len()]
        } else {
            &norm[..]
        };
        let base = trimmed.rsplit('/').next().unwrap_or(trimmed);
        let has_util = base
            .len()
            .checked_sub(".util".len())
            .and_then(|at| base.get(at..))
            .is_some_and(|end| end.eq_ignore_ascii_case(".util"));
        let name = if has_util {
            &base[..base.len() - ".util".len()]
        } else {
            base
        };
        tests.iter().any(|test| {
            if ignore_case {
                name.eq_ignore_ascii_case(test)
            } else {
                name == *test
            }
        })
    };
    matches(&target.replace('\\', "/")) || target.contains('\\') && matches(&unescaped(target))
}

/// The option as the `go` rows have it: `--run` and `-test.run` are `-run`.
fn go_option(word: &str) -> String {
    let word = match word.strip_prefix("--") {
        Some(name) if !name.is_empty() => format!("-{name}"),
        _ => word.to_owned(),
    };
    match word.strip_prefix("-test.") {
        // `-c` has no such form, so the test program gets it.
        Some(name) if name != "c" => format!("-{name}"),
        _ => word,
    }
}

/// Whether the program takes the flag itself. `go test a -v b -c` gives `b -c` to the test
/// program, since options end the packages.
fn is_own(program: &str, arguments: &[String], flag: &str) -> bool {
    let (mut operands, mut ended) = (false, false);
    for word in targets(program, arguments) {
        if word == flag {
            return true;
        }
        if word.starts_with('-') {
            ended = operands;
        } else if ended {
            return false;
        } else {
            operands = true;
        }
    }
    false
}

/// The arguments that are no value of an option. After `--` each one is an operand.
fn targets<'a>(program: &str, arguments: &'a [String]) -> impl Iterator<Item = &'a String> {
    let values = options_of("values", program);
    let (mut value, mut options) = (false, true);
    arguments.iter().filter(move |word| {
        let target = !value;
        let word = unescaped(word);
        options &= value || word != "--";
        value = options && !value && values.contains(&&word[..]);
        target
    })
}

/// How an action is looked for where an option that no row has, or a word that the shell
/// expands, precedes it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sight {
    /// Nothing unknown precedes it.
    Certain,
    /// An unknown option takes no word, and an expansion is no action.
    Visible,
    /// An unknown option can take the next word, and an expansion can be any words.
    Possible,
}

/// The words after `action`, where it is the program's subcommand. Options can precede it.
/// The value of one is no action, as in `git -C status` or `npm -w test`.
fn after_action<'a>(
    program: &str,
    mut words: &'a [String],
    action: &[&str],
    sight: Sight,
) -> Option<&'a [String]> {
    let values = options_of("values", program);
    let flags = options_of("flags", program);
    // `-C` is also `-CVALUE`, and `-qv` two options.
    let attached = |word: &str| {
        let mut short = values.iter().filter(|value| value.len() == 2);
        short.any(|value| word.len() > 2 && word.starts_with(value))
    };
    let group = |word: &str| {
        let mut letters = word.chars().skip(1);
        letters.all(|c| {
            flags
                .iter()
                .any(|flag| flag.strip_prefix('-') == Some(c.encode_utf8(&mut [0; 4])))
        })
    };
    let mut open = false;
    loop {
        if let Some(rest) = starts_action(program, words, action, sight) {
            return Some(rest);
        }
        let [word, rest @ ..] = words else {
            return None;
        };
        words = rest;
        if values.contains(&&word[..]) {
            let [value, rest @ ..] = words else {
                return None;
            };
            if sight == Sight::Possible && is_several(value) {
                return Some(words);
            }
            (words, open) = (rest, false);
        } else if word.starts_with('-') {
            let known = flags.contains(&&word[..])
                || word == "--"
                || word.starts_with("--no-")
                || word.contains('=')
                || attached(word)
                || group(word);
            if !known && sight == Sight::Certain {
                return None;
            }
            open = !known;
            // `npm` takes a value for a flag too.
            if let [value, rest @ ..] = words
                && matches!(&value[..], "true" | "false")
            {
                (words, open) = (rest, false);
            }
        } else if word.starts_with(['+', '$']) {
            if sight == Sight::Certain {
                return None;
            }
        } else if open && sight == Sight::Possible {
            open = false;
        } else {
            return None;
        }
    }
}

/// The words after `action`, where it begins with the first word.
fn starts_action<'a>(
    program: &str,
    words: &'a [String],
    action: &[&str],
    sight: Sight,
) -> Option<&'a [String]> {
    let [want, action @ ..] = action else {
        return Some(words);
    };
    let [word, words @ ..] = words else {
        return None;
    };
    if sight == Sight::Possible && is_expanded(word) {
        return Some(words);
    }
    // After `-m`, Python runs the package `NAME` also by its module `NAME.__main__`.
    let is_module = |word: &str, want: &str| word.strip_suffix(".__main__") == Some(want);
    let after_option = |words: &'a [String]| match (words, action) {
        ([name, rest @ ..], [module, action @ ..]) if *want == "-m" && is_module(name, module) => {
            after_action(program, rest, action, sight)
        }
        _ => starts_action(program, words, action, sight),
    };
    if word == want {
        // Options can also stand between two words, as in `npm run --silent test`.
        return if want.starts_with('-') {
            after_option(words)
        } else {
            after_action(program, words, action, sight)
        };
    }
    // `-m NAME` is also `-mNAME`, and `-Bm NAME` after other short options.
    let short = want.strip_prefix('-').filter(|want| want.len() == 1)?;
    let options = word
        .strip_prefix('-')
        .filter(|word| !word.starts_with('-'))?;
    match (options.split_once(short)?.1, action) {
        ("", _) => after_option(words),
        (name, [want, action @ ..]) if name == *want || short == "m" && is_module(name, want) => {
            starts_action(program, words, action, sight)
        }
        _ => None,
    }
}
