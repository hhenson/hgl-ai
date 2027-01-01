//! Compare command words with names in a Git tree or pack on any host.
//! These are lexical names only. Never use them to authorize file access.

/// Process both inputs as one sequence of slash-separated components.
/// Empty components and dots disappear. A parent at the root stays there.
pub fn resolve(cwd: &str, word: &str) -> String {
    let mut parts = Vec::new();
    for part in cwd.split('/').chain(word.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

/// Candidate file names in a command, using the reviewed plan's word
/// boundaries. This does no shell parsing or expansion.
pub fn candidates<'a>(cwd: &'a str, command: &'a str) -> impl Iterator<Item = String> + 'a {
    command
        .split(|c: char| !(c.is_ascii_alphanumeric() || "_-./+@%".contains(c)))
        .map(|word| resolve(cwd, word))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parents_cross_the_boundary_between_directory_and_word() {
        for (cwd, word, name) in [
            ("", "./tests//unit", "tests/unit"),
            ("a/./b", "../pack.sh", "a/pack.sh"),
            ("a/../b/", "/file", "b/file"),
            ("a", "../../../file", "file"),
            ("a", "..", ""),
            ("", "a\\b", "a\\b"),
        ] {
            assert_eq!(resolve(cwd, word), name);
        }
    }

    #[test]
    fn plan_words_keep_their_punctuation_and_order() {
        let paths: Vec<_> = candidates("src", "sh '../run_2-1+@%' && ./next.sh").collect();
        assert_eq!(
            paths,
            [
                "src/sh",
                "src",
                "run_2-1+@%",
                "src",
                "src",
                "src",
                "src",
                "src/next.sh"
            ]
        );
    }
}
