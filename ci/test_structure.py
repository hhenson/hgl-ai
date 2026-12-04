"""Exercise the structure ratchet (docs/design.md §13.5, CRATE-5 and CRATE-6) on git trees."""

import importlib.util
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import textwrap
import unittest

SPEC = importlib.util.spec_from_file_location("check_structure", Path(__file__).with_name("check-structure.py"))
structure = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = structure
SPEC.loader.exec_module(structure)

GROUPS = {
    "crates/gh/src/forge": "forge",
    "crates/gh/src/gate": "gate",
    "crates/gh/src/coord": "coord",
    "crates/gh/src/bump": "release",
}
PARSER = 'pub fn next_links(h: &str) -> Vec<&str> { h.split("rel=\\"next\\"").collect() }\n'
CLIENT = "pub fn client() -> reqwest::Client { reqwest::Client::builder().build().unwrap() }\n"
ENV = {
    **os.environ,
    "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@example.invalid",
    "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@example.invalid",
}


class StructureTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.git("init", "-q", "-b", "main")
        self.write("crates/gh/src/lib.rs", "pub mod forge;\npub mod gate;\npub mod coord;\npub mod bump;\n")
        self.write("crates/gh/src/forge.rs", "pub mod a;\npub mod b;\n")
        self.write("crates/gh/src/forge/a.rs", PARSER)
        self.write("crates/gh/src/forge/b.rs", PARSER)
        self.write("crates/gh/src/gate.rs", "pub fn gate() {}\n")
        self.write("crates/gh/src/coord.rs", "pub fn coord() {}\n")
        self.write("crates/gh/src/bump.rs", "pub fn bump() {}\n")
        self.write("crates/config/src/tier3-baseline.txt", "crates/gh/src/gate.rs\n")
        self.baseline({
            ("link-header", "crates/gh/src/forge/a.rs"): (1, "parser a"),
            ("link-header", "crates/gh/src/forge/b.rs"): (1, "parser b"),
        })
        self.commit("base")
        self.git("checkout", "-q", "-b", "change")

    def tearDown(self):
        self.tmp.cleanup()

    def git(self, *args):
        return subprocess.run(["git", "-C", str(self.root), *args], check=True, env=ENV, capture_output=True, text=True)

    def write(self, path, text):
        target = self.root / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(textwrap.dedent(text))

    def move(self, old, new):
        (self.root / new).parent.mkdir(parents=True, exist_ok=True)
        self.git("mv", old, new)

    def remove(self, path):
        (self.root / path).unlink()

    def commit(self, message):
        self.git("add", "-A")
        self.git("commit", "-q", "-m", message)

    def baseline(self, rows, groups=GROUPS):
        lines = [f"group\t{key}\t{group}\tgroup reason" for key, group in groups.items()]
        lines += [f"{kind}\t{key}\t{count}\t{reason}" for (kind, key), (count, reason) in rows.items()]
        self.write(structure.BASELINE, "\n".join(lines) + "\n")

    def check(self, base="main"):
        self.git("add", "-A")
        errors, changes, _, _ = structure.check(self.root, base)
        return errors, changes

    def assertPasses(self):
        errors, changes = self.check()
        self.assertEqual(errors, [])
        return changes

    def assertFails(self, *fragments):
        errors, _ = self.check()
        for fragment in fragments:
            self.assertTrue(any(fragment in error for error in errors), (fragment, errors))
        return errors

    def test_the_base_tree_passes(self):
        self.assertPasses()

    def test_a_count_that_rises_fails(self):
        self.write("crates/gh/src/gate.rs", "pub fn gate<G: crate::exec::Gh>(g: &G) {}\n")
        self.baseline({
            ("link-header", "crates/gh/src/forge/a.rs"): (1, "parser a"),
            ("link-header", "crates/gh/src/forge/b.rs"): (1, "parser b"),
            ("gh-bound", "crates/gh/src/gate.rs"): (1, "new runner use"),
        })
        self.assertFails("gh-bound: total 1 rises above 0")

    def test_a_rise_within_a_counted_file_fails(self):
        self.write("crates/gh/src/gate.rs", "pub fn gate(g: &impl Gh) {}\n")
        self.baseline({
            ("link-header", "crates/gh/src/forge/a.rs"): (1, "parser a"),
            ("link-header", "crates/gh/src/forge/b.rs"): (1, "parser b"),
            ("gh-bound", "crates/gh/src/gate.rs"): (1, "runner use"),
        })
        self.commit("one bound on main")
        self.git("branch", "-f", "main")
        self.write("crates/gh/src/gate.rs", "pub fn gate(g: &impl Gh, h: &dyn Gh) {}\n")
        self.assertFails("crates/gh/src/gate.rs:1: baseline gh-bound 1, counted 2; a rise is rejected")

    def test_a_counted_file_with_no_entry_fails(self):
        self.write("crates/gh/src/coord.rs", CLIENT)
        self.assertFails("crates/gh/src/coord.rs:1: http-client counted 1 with no baseline entry")

    def test_an_entry_whose_file_is_gone_fails(self):
        self.remove("crates/gh/src/forge/b.rs")
        self.write("crates/gh/src/forge.rs", "pub mod a;\n")
        self.assertFails("crates/gh/src/forge/b.rs: baseline link-header entry is stale")

    def test_a_fall_with_the_old_baseline_fails_and_names_the_entry(self):
        self.write("crates/gh/src/forge/b.rs", "pub fn plain() {}\n")
        self.assertFails("crates/gh/src/forge/b.rs: baseline link-header entry is stale (counted 0)")

    def test_a_fall_with_the_baseline_lowered_passes(self):
        self.write("crates/gh/src/forge/b.rs", "pub fn plain() {}\n")
        self.baseline({("link-header", "crates/gh/src/forge/a.rs"): (1, "parser a")})
        self.assertIn("removed: link-header crates/gh/src/forge/b.rs 1", self.assertPasses())

    def test_test_code_is_not_counted(self):
        self.write("crates/gh/src/coord.rs", f"""\
            pub fn coord() {{}}
            #[cfg(test)]
            mod tests;
            #[cfg(test)]
            mod inline {{
                {CLIENT}
                fn f(g: &impl Gh) {{ let _ = ForgeProvider::Github; }}
            }}
            #[cfg(all(test, feature = "integration-tests"))]
            #[path = "tests/live.rs"]
            mod live;
            """)
        self.write("crates/gh/src/coord/tests.rs", CLIENT + PARSER)
        self.write("crates/gh/src/tests/live.rs", CLIENT)
        self.write("crates/gh/tests/cli.rs", CLIENT + PARSER)
        self.write("crates/gh/src/unreached.rs", CLIENT)
        self.write("crates/gh/src/gate.rs", "// reqwest::Client::builder() in a comment\npub fn gate() {}\n")
        self.assertPasses()

    def test_two_parsers_replaced_by_one_at_a_new_path_pass(self):
        self.remove("crates/gh/src/forge/a.rs")
        self.remove("crates/gh/src/forge/b.rs")
        self.write("crates/gh/src/forge.rs", "pub mod http;\n")
        self.write("crates/gh/src/forge/http.rs", PARSER + "pub fn other() {}\n" * 40)
        self.baseline({
            ("link-header", "crates/gh/src/forge/http.rs"): (
                1, "one parser for crates/gh/src/forge/a.rs and crates/gh/src/forge/b.rs"
            ),
        })
        changes = self.assertPasses()
        self.assertIn("added: link-header crates/gh/src/forge/http.rs 1", changes)
        self.assertIn("removed: link-header crates/gh/src/forge/a.rs 1", changes)

    def test_a_parser_added_beside_the_old_ones_fails_unedited_and_edited(self):
        self.write("crates/gh/src/forge.rs", "pub mod a;\npub mod b;\npub mod c;\n")
        self.write("crates/gh/src/forge/c.rs", PARSER)
        self.assertFails("crates/gh/src/forge/c.rs:1: link-header counted 1 with no baseline entry")
        self.baseline({
            ("link-header", "crates/gh/src/forge/a.rs"): (1, "parser a"),
            ("link-header", "crates/gh/src/forge/b.rs"): (1, "parser b"),
            ("link-header", "crates/gh/src/forge/c.rs"): (1, "parser c, reviewed"),
        })
        self.assertFails("link-header: total 3 rises above 2 at the merge base")

    def test_a_relocated_entry_must_name_what_it_replaces(self):
        self.remove("crates/gh/src/forge/b.rs")
        self.write("crates/gh/src/forge.rs", "pub mod a;\npub mod c;\n")
        self.write("crates/gh/src/forge/c.rs", PARSER + "pub fn other() {}\n" * 40)
        self.baseline({
            ("link-header", "crates/gh/src/forge/a.rs"): (1, "parser a"),
            ("link-header", "crates/gh/src/forge/c.rs"): (1, "a parser"),
        })
        self.assertFails("new link-header entry crates/gh/src/forge/c.rs names none of the entries it replaces")

    def test_a_file_moved_with_its_entry_rewritten_passes(self):
        self.move("crates/gh/src/forge/b.rs", "crates/gh/src/forge/moved.rs")
        self.write("crates/gh/src/forge.rs", "pub mod a;\npub mod moved;\n")
        self.baseline({
            ("link-header", "crates/gh/src/forge/a.rs"): (1, "parser a"),
            ("link-header", "crates/gh/src/forge/moved.rs"): (1, "parser b, moved from crates/gh/src/forge/b.rs"),
        })
        changes = self.assertPasses()
        self.assertIn("moved: link-header crates/gh/src/forge/b.rs -> crates/gh/src/forge/moved.rs", changes)

    def test_no_merge_base_fails(self):
        self.git("checkout", "-q", "--orphan", "unrelated")
        self.commit("unrelated")
        with self.assertRaisesRegex(LookupError, "no merge base"):
            structure.check(self.root, "main")
        with self.assertRaisesRegex(LookupError, "no merge base"):
            structure.check(self.root, "no-such-ref")

    def test_the_change_that_adds_the_check_is_judged_on_its_own_baseline(self):
        self.git("checkout", "-q", "main")
        self.git("rm", "-q", structure.BASELINE)
        self.commit("before the check")
        self.git("checkout", "-q", "-b", "adds-the-check")
        self.baseline({
            ("link-header", "crates/gh/src/forge/a.rs"): (1, "parser a"),
            ("link-header", "crates/gh/src/forge/b.rs"): (1, "parser b"),
        })
        changes = self.assertPasses()
        self.assertIn("no ci/structure-baseline.tsv at the merge base: judged against the one carried", changes)
        self.write("crates/gh/src/coord.rs", CLIENT)
        self.assertFails("crates/gh/src/coord.rs:1: http-client counted 1 with no baseline entry")

    def test_edges_between_groups_are_counted_by_module_pair(self):
        self.write("crates/gh/src/gate.rs", """\
            use crate::{coord::coord, forge::{a::next_links, b}};
            pub mod inner;
            pub fn gate() { crate::coord::coord(); let _ = crate::gate::gate; }
            """)
        self.write("crates/gh/src/gate/inner.rs", "use super::super::bump::bump;\nuse super::gate;\n")
        errors = self.assertFails(
            "gate>coord: edge counted 1 with no baseline entry (crates/gh/src/gate->crates/gh/src/coord)",
            "gate>forge: edge counted 1",
            "gate>release: edge counted 1",
        )
        self.assertEqual(len([error for error in errors if "edge counted" in error]), 3)

    def test_a_module_without_a_group_fails(self):
        self.write("crates/gh/src/lib.rs", "pub mod forge;\npub mod gate;\npub mod coord;\npub mod bump;\npub mod new;\n")
        self.write("crates/gh/src/new.rs", "pub fn new() {}\n")
        self.assertFails("crates/gh/src/new.rs: module has no group")

    def test_provider_names_and_runner_bounds_outside_their_places_are_counted(self):
        self.write("crates/gh/src/forge/a.rs", PARSER + "fn f(g: &impl Gh) { let _ = ForgeProvider::Forgejo; }\n")
        self.write("crates/config/src/lib.rs", "fn p() { let _ = ForgeProvider::Github; }\n")
        self.write("crates/gh/src/bump.rs", "fn b<G: Gh>(g: &G) { if ForgeProvider::Github == x {} }\n")
        self.assertFails(
            "crates/gh/src/forge/a.rs:2: provider-branch counted 1",
            "crates/gh/src/bump.rs:1: provider-branch counted 1",
            "crates/gh/src/bump.rs:1: gh-bound counted 1",
        )
        errors, _ = self.check()
        self.assertFalse(any("crates/config" in error for error in errors), errors)
        self.assertFalse(any("forge/a.rs:2: gh-bound" in error for error in errors), errors)

    def test_a_baseline_entry_needs_a_reason(self):
        self.write(structure.BASELINE, "link-header\tcrates/gh/src/forge/a.rs\t1\t\n")
        with self.assertRaisesRegex(ValueError, "empty key or reason"):
            self.check()

    # CRATE-6: the tier-3 baseline against the merge base.

    def test_a_move_with_its_tier3_entry_rewritten_passes(self):
        self.move("crates/gh/src/gate.rs", "crates/forge/src/gate.rs")
        self.write("crates/config/src/tier3-baseline.txt", "crates/forge/src/gate.rs\n")
        self.write("crates/gh/src/lib.rs", "pub mod forge;\npub mod coord;\npub mod bump;\n")
        self.assertPasses()

    def test_a_split_carries_its_origins_tier3_entry(self):
        self.write("crates/gh/src/gate.rs", "pub mod part;\npub fn gate() {}\n")
        self.write("crates/gh/src/gate/part.rs", "pub fn part() {}\n")
        self.write("crates/config/src/tier3-baseline.txt", "crates/gh/src/gate.rs\ncrates/gh/src/gate/part.rs\n")
        self.assertPasses()

    def test_a_new_path_with_an_entry_its_origin_lacked_fails(self):
        self.move("crates/gh/src/coord.rs", "crates/forge/src/coord.rs")
        self.write("crates/gh/src/lib.rs", "pub mod forge;\npub mod gate;\npub mod bump;\n")
        self.write("crates/config/src/tier3-baseline.txt", "crates/gh/src/gate.rs\ncrates/forge/src/coord.rs\n")
        self.assertFails("new entry crates/forge/src/coord.rs has no moved or split origin with an entry")

    def test_an_entry_for_an_unmoved_path_fails(self):
        self.write("crates/config/src/tier3-baseline.txt", "crates/gh/src/gate.rs\ncrates/gh/src/coord.rs\n")
        self.assertFails("new entry crates/gh/src/coord.rs has no moved or split origin")

    def test_an_entry_left_for_a_path_the_move_removed_fails(self):
        self.move("crates/gh/src/gate.rs", "crates/forge/src/gate.rs")
        self.write("crates/gh/src/lib.rs", "pub mod forge;\npub mod coord;\npub mod bump;\n")
        self.assertFails("entry crates/gh/src/gate.rs is left for a path this change removed")


if __name__ == "__main__":
    unittest.main()
