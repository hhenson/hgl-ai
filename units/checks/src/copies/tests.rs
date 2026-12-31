use super::*;
use crate::{change, source::Input, source::Mem};

/// A function `name` whose body is the ten or more lines of `of`.
fn function(name: &str, of: &str, lines: usize) -> String {
    let body: String = (0..lines)
        .map(|n| format!("    let {of}_{n} = {of}(input, {n});\n"))
        .collect();
    format!("fn {name}(input: &str) {{\n{body}}}\n")
}

type Files<'a> = [(&'a str, &'a str)];

/// Each finding of the rule: file, line, whether it is advisory, and the message.
fn found(base: &Files, head: &Files) -> Vec<(String, usize, bool, String)> {
    let input = Input {
        head: Box::new(Mem::new(head.iter().copied())),
        base: Some(Box::new(Mem::new(base.iter().copied()))),
        git: None,
    };
    let report = change::check(&input).unwrap();
    let rule = report.findings().iter().filter(|f| f.rule == RULE);
    rule.map(|f| {
        (
            f.file.clone(),
            f.line.unwrap(),
            f.advisory,
            f.message.clone(),
        )
    })
    .collect()
}

const A: &str = "units/tree/src/a.rs";
const B: &str = "units/tree/src/b.rs";

#[test]
fn a_copy_names_both_places_and_the_function() {
    let old = function("judge", "part", 12);
    let new = function("decide", "part", 12);
    let found = found(&[(A, &old)], &[(A, &old), (B, &new)]);
    let [(file, line, advisory, message)] = &found[..] else {
        panic!("{found:?}");
    };
    assert_eq!((file.as_str(), *line, *advisory), (B, 2, false));
    assert!(
        message
            .starts_with("12 lines, 2 to 13, also stand at units/tree/src/a.rs:2 to 13 (`judge`)"),
        "{message}"
    );
}

#[test]
fn nine_lines_are_no_copy() {
    let old = function("judge", "part", 9);
    let new = function("decide", "part", 9);
    assert_eq!(found(&[(A, &old)], &[(A, &old), (B, &new)]), []);
}

#[test]
fn moved_code_is_no_copy_unless_a_second_place_gets_it() {
    let (old, other) = (function("judge", "part", 12), function("rest", "rest", 3));
    let both = format!("{old}{other}");
    let indented = old.replace("    let", "        let");
    // To another file, within a file, and with the file.
    assert_eq!(found(&[(A, &both)], &[(A, &other), (B, &indented)]), []);
    let turned = format!("{other}{old}");
    assert_eq!(found(&[(A, &both)], &[(A, &turned)]), []);
    assert_eq!(found(&[(A, &old)], &[(B, &old)]), []);
    let twice = found(&[(A, &old)], &[(B, &old), ("units/tree/src/c.rs", &old)]);
    assert_eq!(twice.len(), 1, "{twice:?}");
    assert_eq!(twice[0].0, "units/tree/src/c.rs");
}

#[test]
fn spacing_comments_imports_attributes_and_brackets_do_not_hide_a_copy() {
    let old = function("judge", "part", 10);
    let mut new = String::from("fn decide(input: &str) {\n");
    for n in 0..10 {
        new.push_str(&format!(
            "\t  let part_{n} =  part( input, {n} ); // {n}\n\n    /* why */\n    #[allow(\n        unused\n    )]\n    use std::{{\n        fs,\n    }};\n    {{\n    }}\n"
        ));
    }
    new.push('}');
    let found = found(&[(A, &old)], &[(A, &old), (B, &new)]);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].3.starts_with("10 lines, 2 to "), "{found:?}");
    // They are no lines of a run either.
    let imports: String = (0..12)
        .map(|n| format!("use std::{{\n    a{n},\n}};\n// {n}\n#[a{n}]\n}}\n\n"))
        .collect();
    assert_eq!(counted(&imports), []);
}

#[test]
fn a_run_twice_in_the_change_is_reported_once() {
    let (one, two) = (function("one", "part", 11), function("two", "part", 11));
    let both = format!("{one}{two}");
    for head in [&[(A, both.as_str())][..], &[(A, &one), (B, &two)]] {
        let found = found(&[], head);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].3.contains("a.rs:2 to 12 (`one`)"), "{found:?}");
    }
}

#[test]
fn a_copy_beside_the_original_is_found() {
    let (one, end) = (function("one", "part", 11), function("end", "end", 3));
    let base = format!("{one}{end}");
    for head in [
        format!("{one}{}{end}", function("two", "part", 11)),
        format!("{}{one}{end}", function("two", "part", 11)),
    ] {
        let found = found(&[(A, &base)], &[(A, &head)]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].3.contains("(`one`)"), "{found:?}");
    }
}

#[test]
fn old_copies_are_not_reported_where_a_change_edits_them() {
    let (one, two) = (function("one", "part", 20), function("two", "part", 20));
    let base = [(A, one.as_str()), (B, &two)];
    let edit = |text: &str| text.replace("part(input, 10)", "part(input, 99)");
    assert_eq!(found(&base, &[(A, &edit(&one)), (B, &edit(&two))]), []);
    assert_eq!(found(&base, &[(A, &edit(&one)), (B, &two)]), []);
    let longer = format!("{one}fn more() {{}}\n");
    assert_eq!(found(&base, &[(A, &longer), (B, &two)]), []);
}

#[test]
fn a_unit_and_the_kit_fail_and_another_unit_is_advisory() {
    let old = function("judge", "part", 12);
    let new = function("decide", "part", 12);
    let (kit, cap) = ("kit/src/a.rs", "units/cap/src/a.rs");
    for (from, to, advisory) in [
        (kit, A, false),
        (A, kit, false),
        (kit, "kit/src/b.rs", false),
        (cap, A, true),
        ("integration/landing/src/a.rs", A, true),
    ] {
        let found = found(&[(from, &old)], &[(from, &old), (to, &new)]);
        assert_eq!(found.len(), 1, "{from} {to}: {found:?}");
        assert_eq!((found[0].0.as_str(), found[0].2), (to, advisory), "{from}");
    }
    // The longer copy of another unit does not hide the one that fails.
    let short = function("short", "part", 11);
    let base = [(cap, old.as_str()), (kit, &short)];
    let found = found(&base, &[base[0], base[1], (A, &new)]);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(!found[0].2 && found[0].3.contains(kit), "{found:?}");
}

#[test]
fn a_test_copy_is_advisory() {
    let old = function("judge", "part", 12);
    let new = function("decide", "part", 12);
    let inline = format!("#[cfg(test)]\nmod tests {{\n{new}}}\n");
    for (path, text) in [("units/tree/tests/all.rs", &new), (B, &inline)] {
        let found = found(&[(A, &old)], &[(A, &old), (path, text)]);
        assert_eq!(found.len(), 1, "{path}: {found:?}");
        assert!(found[0].2 && found[0].3.contains("Test code"), "{found:?}");
    }
}

#[test]
fn a_waiver_needs_a_reason_and_a_place_at_the_copy() {
    let old = function("judge", "part", 12);
    let new = function("decide", "part", 12);
    let mark = "// new-copy: exception: they change for different reasons\n";
    let first = "    let part_0";
    for waived in [
        new.replace(first, &format!("    {mark}{first}")),
        format!("{mark}#[inline]\n{new}"),
        new.replacen(";\n", &format!("; {mark}"), 1),
    ] {
        let head = [(A, old.as_str()), (B, &waived)];
        assert_eq!(found(&[(A, &old)], &head), [], "{waived}");
    }
    let elsewhere = format!("{mark}fn other() {{}}\n{new}");
    let literal = format!("const S: &str = \"{}\";\n{new}", mark.trim());
    let bare = format!("// new-copy: exception:\n{new}");
    for refused in [elsewhere, literal, bare] {
        let head = [(A, old.as_str()), (B, &refused)];
        assert_eq!(found(&[(A, &old)], &head).len(), 1, "{refused}");
    }
}

#[test]
fn added_lines_are_those_that_the_old_text_has_not() {
    let marks = |old: &[u32], new: &[u32]| -> String {
        let added = added(old, new);
        added.iter().map(|&a| if a { '+' } else { '.' }).collect()
    };
    assert_eq!(marks(&[], &[1, 2]), "++");
    assert_eq!(marks(&[1, 2, 3], &[1, 9, 2, 3]), ".+..");
    assert_eq!(marks(&[1, 2, 3, 4, 5], &[9, 4, 1, 2, 3, 9]), "++...+");
    // No line is there once: the longest common part.
    assert_eq!(
        marks(&[1, 2, 1, 2], &[2, 2, 1, 1, 2, 2, 1])
            .matches('.')
            .count(),
        3
    );
    assert_eq!(marks(&[1, 1, 2, 2], &[3, 1, 1, 3, 2, 2, 3]), "+..+..+");
}
