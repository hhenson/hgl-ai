use super::kept::{few_edits, keep_longest, kept};
use super::lines::{counted, functions};
use super::*;
use crate::{change, source::Mem};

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
    let tree = |files: &Files| Mem::new(files.iter().copied());
    let found = change::found(RULE, tree(base), tree(head)).into_iter();
    found
        .map(|f| (f.file, f.line.unwrap(), f.advisory, f.message))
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
        message.starts_with(
            "12 lines of Rust, 2 to 13 (`decide`), also stand at units/tree/src/a.rs:2 to 13 (`judge`)"
        ),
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
    assert!(
        found[0].3.starts_with("10 lines of Rust, 2 to "),
        "{found:?}"
    );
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
fn a_copy_fails_wherever_the_two_places_are() {
    let old = function("judge", "part", 12);
    let new = function("decide", "part", 12);
    let (kit, cap, lib) = ("kit/src/a.rs", "units/cap/src/a.rs", "libs/recipe/src/a.rs");
    for (from, to) in [
        (kit, A),
        (A, kit),
        (kit, "kit/src/b.rs"),
        (cap, A),
        (lib, A),
        (A, lib),
        ("integration/landing/src/a.rs", A),
    ] {
        let found = found(&[(from, &old)], &[(from, &old), (to, &new)]);
        assert_eq!(found.len(), 1, "{from} {to}: {found:?}");
        assert_eq!((found[0].0.as_str(), found[0].2), (to, false), "{from}");
    }
}

#[test]
fn a_test_copy_also_fails() {
    let old = function("judge", "part", 12);
    let new = function("decide", "part", 12);
    let inline = format!("#[cfg(test)]\nmod tests {{\n{new}}}\n");
    for (path, text) in [("units/tree/tests/all.rs", &new), (B, &inline)] {
        let found = found(&[(A, &old)], &[(A, &old), (path, text)]);
        assert_eq!(found.len(), 1, "{path}: {found:?}");
        assert!(!found[0].2, "{found:?}");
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
    // Inside the run, at its end, and above another statement of the function.
    let inside = new.replace("    let part_5", &format!("    {mark}    let part_5"));
    let last = new.replace(", 11);", &format!(", 11); {}", mark.trim()));
    let other = new.replace(first, &format!("    {mark}    other();\n{first}"));
    for refused in [elsewhere, literal, bare, inside, last, other] {
        let head = [(A, old.as_str()), (B, &refused)];
        assert_eq!(found(&[(A, &old)], &head).len(), 1, "{refused}");
    }
}

#[test]
fn an_edit_of_both_old_copies_is_no_new_copy_unless_it_adds_ten_lines() {
    let (one, two) = (function("one", "part", 12), function("two", "part", 12));
    let base = [(A, one.as_str()), (B, &two)];
    let edit = |text: &str| text.replace("= part(", "= whole(");
    assert_eq!(found(&base, &[(A, &edit(&one)), (B, &edit(&two))]), []);
    let both = format!("{one}{two}");
    assert_eq!(found(&[(A, &both)], &[(A, &edit(&both))]), []);
    let grow = |text: &str, lines| {
        let body = function("x", "more", lines);
        let body = body.split_once('\n').unwrap().1.trim_end_matches("}\n");
        edit(text).replace("}\n", &format!("{body}}}\n"))
    };
    let grown = found(&base, &[(A, &grow(&one, 9)), (B, &grow(&two, 9))]);
    assert_eq!(grown, []);
    let grown = found(&base, &[(A, &grow(&one, 10)), (B, &grow(&two, 10))]);
    assert_eq!(grown.len(), 1, "{grown:?}");
    // Two functions that were no copies become one.
    let other = function("two", "other", 12);
    let same = found(
        &[(A, &one), (B, &other)],
        &[(A, &edit(&one)), (B, &edit(&two))],
    );
    assert_eq!(same.len(), 1, "{same:?}");
}

/// The lines `step(n);` of a range.
fn steps(lines: Range<usize>) -> String {
    lines.map(|n| format!("step({n});\n")).collect()
}

const C: &str = "units/tree/src/c.rs";

#[test]
fn whole_parts_that_are_put_together_are_moved_and_cut_ones_are_not() {
    let whole = steps(0..24);
    let apart = format!("{}between();\n{}", steps(12..24), steps(0..12));
    let base = [(A, whole.as_str()), (B, &apart)];
    assert_eq!(found(&base, &[(A, &whole), (C, &whole)]), []);
    assert_eq!(found(&base, &[(A, &whole), (B, "x();\n"), (C, &whole)]), []);
    // Two runs that overlap give no longer one: line 11 of it was moved from nowhere.
    let (whole, parts) = (
        steps(1..12),
        format!("{}x();\n{}", steps(1..11), steps(2..12)),
    );
    let base = [(A, whole.as_str()), (B, &parts)];
    let told = found(&base, &[(A, &whole), (C, &whole)]);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].3.starts_with("11 lines of Rust"), "{told:?}");
}

#[test]
fn a_waiver_of_one_source_hides_no_shorter_copy_of_another() {
    let (long, short) = (steps(0..12), steps(2..12));
    let base = [(A, long.as_str()), (B, &short)];
    let new = format!("// new-copy: exception: a reason\n{long}");
    let told = found(&base, &[base[0], base[1], (C, &new)]);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].1 == 4 && told[0].3.contains(B), "{told:?}");
    // Without it the longer one says all that the author needs.
    let told = found(&base, &[base[0], base[1], (C, &long)]);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].3.contains(A), "{told:?}");
}

#[test]
fn an_old_block_is_credited_to_one_copy() {
    let block = steps(0..10);
    let twice = format!("{block}between();\n{block}");
    let new = steps(100..120);
    for base in [[(A, &block), (B, &twice)], [(A, &twice), (B, &block)]] {
        let base = base.map(|(path, text)| (path, text.as_str()));
        let told = found(&base, &[(A, &new), (B, &new)]);
        assert_eq!(told.len(), 1, "{told:?}");
        let less = steps(100..119);
        assert_eq!(found(&base, &[(A, &less), (B, &less)]), []);
    }
}

#[test]
fn the_two_places_of_a_copy_in_one_file_share_no_line() {
    for lines in [25, 40] {
        let told = found(&[], &[(A, &"same();\n".repeat(lines))]);
        assert!(!told.is_empty() && told.len() < 4, "{told:?}");
        for (_, first, _, message) in &told {
            let there = message.split_once("a.rs:").unwrap().1;
            let mut ends = there.split(['.', ' ']).filter_map(|word| word.parse().ok());
            let (_, last): (usize, usize) = (ends.next().unwrap(), ends.next().unwrap());
            assert!(last < *first, "{message}");
        }
    }
    let block = steps(0..12);
    let told = found(&[], &[(A, &block.repeat(3))]);
    let lines: Vec<_> = told.iter().map(|f| f.1).collect();
    assert_eq!(lines, [13, 25], "{told:?}");
}

#[test]
fn copies_of_two_places_that_overlap_are_both_told() {
    let (one, two, new) = (steps(1..11), steps(10..20), steps(1..20));
    let mark = "// new-copy: exception: a reason\n";
    let base = [(A, one.as_str()), (B, &two)];
    let told = found(&base, &[base[0], base[1], (C, &new)]);
    let lines: Vec<_> = told.iter().map(|f| (f.1, f.3.contains(A))).collect();
    assert_eq!(lines, [(1, true), (10, false)], "{told:?}");
    // A waiver of the first is none of the second.
    let waived = format!("{mark}{new}");
    let told = found(&base, &[base[0], base[1], (C, &waived)]);
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].3.contains(B), "{told:?}");
}

#[test]
fn the_text_of_a_string_keeps_its_spaces() {
    let texts = |text: &str| -> Vec<String> {
        let lines = counted(text).into_iter();
        lines.map(|(_, line)| line).collect()
    };
    assert_ne!(texts("say(\"fall back\");"), texts("say(\"fallback\");"));
    assert_ne!(texts("say(r\"a\n  b\");"), texts("say(r\"a\n b\");"));
    assert_eq!(texts("say( \"a b\" );"), texts("say(\"a b\");"));
    // What follows a `\` at the end of a line is no part of the text.
    assert_eq!(
        texts("say(\"a \\\n    b c\");"),
        texts("say(\"a \\\n  b c\");")
    );
    assert_ne!(
        texts("say(\"a \\\n  b c\");"),
        texts("say(\"a \\\n  bc\");")
    );
}

#[test]
fn a_raw_name_is_a_function() {
    let found = functions("fn r#match() {\n    a();\n}\n");
    let names: Vec<_> = found.iter().map(|f| (&*f.name, f.first, f.last)).collect();
    assert_eq!(names, [("r#match", 1, 3)]);
}

#[test]
fn kept_lines_are_those_of_the_old_text() {
    let marks = |old: &[u32], new: &[u32]| -> String {
        let kept = kept(old, new);
        for (line, place) in kept.iter().enumerate() {
            assert!(place.is_none_or(|place| old[place] == new[line]));
        }
        assert!(kept.iter().flatten().is_sorted_by(|a, b| a < b));
        let marks = kept
            .iter()
            .map(|place| if place.is_some() { '.' } else { '+' });
        marks.collect()
    };
    assert_eq!(marks(&[], &[1, 2]), "++");
    assert_eq!(marks(&[1, 2, 3], &[1, 9, 2, 3]), ".+..");
    assert_eq!(marks(&[1, 2, 3, 4, 5], &[9, 4, 1, 2, 3, 9]), "++...+");
    // No line is there once: the longest common part.
    let mixed = marks(&[1, 2, 1, 2], &[2, 2, 1, 1, 2, 2, 1]);
    assert_eq!(mixed.matches('.').count(), 3);
    assert_eq!(marks(&[1, 1, 2, 2], &[3, 1, 1, 3, 2, 2, 3]), "+..+..+");
    // Too large for one table: what stays is still told from what is added.
    let old: Vec<u32> = (0..2_100).map(|n| n % 7 + 1).collect();
    let new: Vec<u32> = [&[8, 8][..], &old, &[9, 9]].concat();
    let old = [&[5, 5][..], &old, &[6, 6]].concat();
    assert_eq!(marks(&old, &new), format!("++{}++", ".".repeat(2_100)));
    // The work is bounded where nothing is the same, and where all of it is.
    let (some, others): (Vec<u32>, Vec<u32>) = (0..200_000).map(|n| (n % 9, n % 9 + 9)).unzip();
    assert!(kept(&some, &others).iter().all(Option::is_none));
    let shifted = [&[20], &some[..], &[21]].concat();
    let places = kept(&[&[22], &some[..], &[23]].concat(), &shifted);
    assert_eq!(places.iter().flatten().count(), some.len());
}

#[test]
fn both_comparisons_keep_as_many_lines() {
    let mut seed = 7_u32;
    let mut text = |lines: usize| -> Vec<u32> {
        let mut next = || {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) % 4
        };
        (0..lines).map(|_| next()).collect()
    };
    for round in 0..200 {
        let (old, new) = (text(round % 17), text(round % 13));
        let mut longest = vec![None; new.len()];
        keep_longest(&old, &new, 0, &mut longest);
        let mut pairs = few_edits(&old, &new).unwrap();
        pairs.sort_unstable();
        assert!(pairs.iter().all(|&(l, r)| old[l] == new[r]));
        assert!(pairs.is_sorted_by(|a, b| a.0 < b.0 && a.1 < b.1));
        assert_eq!(
            pairs.len(),
            longest.iter().flatten().count(),
            "{old:?} {new:?}"
        );
    }
}

#[test]
fn lines_that_stay_pay_for_no_move() {
    let (short, long) = (steps(2..12), steps(1..12));
    let base = [(A, short.as_str()), (B, &long)];
    // Only the last line of B goes, or all but nine lines of it, which stay.
    for rest in [steps(1..11), steps(2..11)] {
        let told = found(&base, &[(A, &short), (B, &rest), (C, &short)]);
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].0 == C && told[0].3.contains(A), "{told:?}");
    }
    assert_eq!(found(&base, &[(A, &short), (C, &short)]), []);
}

#[test]
fn a_block_is_moved_as_often_as_it_goes() {
    let blocks = |name: &str, count: usize| -> String {
        let block = steps(0..10);
        (0..count)
            .map(|n| format!("{block}{name}({n});\n"))
            .collect()
    };
    let old = blocks("old", 200);
    assert_eq!(found(&[(A, &old)], &[(B, &blocks("new", 200))]), []);
    // The one that is more than went is a copy.
    let told = found(&[(A, &old)], &[(B, &blocks("new", 201))]);
    assert_eq!(told.len(), 1, "{told:?}");
    // A copy of each block that stays is told, past the limit too.
    let told = found(&[(A, &old)], &[(A, &old), (B, &blocks("new", 100))]);
    assert_eq!(told.len(), 100, "{told:?}");
}

#[test]
fn a_whole_move_goes_before_its_parts() {
    let apart = |lines: Range<usize>, name: &str| -> String {
        let block = steps(lines);
        (0..65).map(|n| format!("{block}{name}({n});\n")).collect()
    };
    let whole = steps(1..12);
    let parts = [apart(1..11, "one"), apart(2..12, "two")].concat();
    for old in [format!("{parts}{whole}"), format!("{whole}{parts}")] {
        let base = [(A, whole.as_str()), (B, &old)];
        assert_eq!(found(&base, &[(A, &whole), (C, &whole)]), []);
        let twice = format!("{whole}between();\n{whole}");
        let told = found(&base, &[(A, &whole), (C, &twice)]);
        assert_eq!(told.len(), 1, "{told:?}");
    }
}

#[test]
fn pieces_are_the_longest_and_share_no_line() {
    fn side(text: &[u32]) -> Side<'_> {
        let open = vec![true; text.len() - RUN + 1];
        Side { text, open }
    }
    let told = |left: &[u32], right: &[u32], one_text| -> Vec<(usize, usize, usize)> {
        let pieces = pieces(side(left), side(right), one_text).into_iter();
        pieces.map(|p| (p.left, p.right, p.lines)).collect()
    };
    let (block, other): (Vec<u32>, Vec<u32>) = ((1..31).collect(), (51..62).collect());
    let left = [&block[..], &[99], &other].concat();
    let right = [&other[..], &[98], &block[..12], &[97], &block].concat();
    assert_eq!(told(&left, &right, false), [(0, 25, 30), (31, 0, 11)]);
    let twice = [&block[..], &block].concat();
    assert_eq!(told(&twice, &twice, true), [(0, 30, 30)]);
    // One line over and over, in a time that does not grow with its square.
    let same = vec![7; 50_000];
    assert_eq!(told(&same, &same[..40_000], false)[0], (0, 0, 40_000));
    assert_eq!(told(&same, &same, true), [(0, 25_000, 25_000)]);
}

#[test]
fn a_run_that_passes_says_what_it_reads() {
    let input = crate::source::Input {
        head: Box::new(Mem::default()),
        base: Some(Box::new(Mem::default())),
        git: None,
    };
    let rules = [RULE.to_owned()];
    let done = change::check(&input)
        .unwrap()
        .only(&rules)
        .finish()
        .unwrap();
    assert!(
        done.text.contains("new-copy reads Rust only"),
        "{}",
        done.text
    );
    assert_eq!(done.value["reads"]["new-copy"], serde_json::json!(["rust"]));
}

#[test]
fn a_production_copy_past_many_test_places_still_fails() {
    let block = steps(0..10);
    let tests: String = (0..MANY)
        .map(|n| format!("fn test_{n}() {{\n{block}    unique_{n}();\n}}\n"))
        .collect();
    let base_a = format!("#[cfg(test)]\nmod tests {{\n{tests}}}\nfn prod() {{\n{block}}}\n");
    let copy_b = format!("fn prod_copy() {{\n{block}}}\n");
    let told = found(&[(A, &base_a)], &[(A, &base_a), (B, &copy_b)]);
    let [(file, _, advisory, _)] = &told[..] else {
        panic!("{told:?}");
    };
    assert_eq!((file.as_str(), *advisory), (B, false));
}
