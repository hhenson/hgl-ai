"""Exercise the structure ratchet (docs/design.md §13.5, CRATE-5 and CRATE-6) on git trees."""

import importlib.util
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import textwrap
import tomllib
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
    **{key: value for key, value in os.environ.items() if key != "HGL_AI_STRUCTURE_BASE"},
    "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@example.invalid",
    "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@example.invalid",
}
PARSER_ROWS = {
    ("link-header", "crates/gh/src/forge/a.rs"): (1, "parser a"),
    ("link-header", "crates/gh/src/forge/b.rs"): (1, "parser b"),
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
        self.baseline(PARSER_ROWS)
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

    def baseline(self, rows, groups=GROUPS, *, bridge=True):
        lines = [structure.BRIDGE_BASELINE] if bridge else []
        lines += [f"group\t{key}\t{group}\tgroup reason" for key, group in groups.items()]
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

    def test_bridge_counts_follow_module_and_crate_ownership(self):
        source = '''
            fn run() {
                let _ = (Runtime::Kimi, "CLAUDE_CONFIG_DIR");
                let _ = (Role::Reviewer, "implementor");
                Command::new("git");
                lookup.issue_title(repo, issue);
                Command::new("forge");
                gh.is_dir();
                // Runtime::Codex, Role::Implementor
            }
            #[cfg(test)]
            fn test() { Command::new("git"); }
        '''
        bridge = "crates/bridge/src/lib.rs"
        seats = ["crates/bridge/src/seats/run.rs", "crates/seats/src/lib.rs"]
        roles = ["crates/bridge/src/roles.rs", "crates/roles/src/lib.rs", "crates/roles/src/seats.rs"]
        self.write(bridge, "mod seats;\nmod roles;\n#[cfg(test)]\nmod tests;\n" + source)
        self.write("crates/bridge/src/seats.rs", "mod run;\n")
        self.write("crates/bridge/src/tests.rs", source)
        self.write("crates/hgl-ai/src/lib.rs", source)
        for path in seats + roles:
            self.write(path, source)
        self.write("crates/roles/src/lib.rs", "mod seats;\n" + source)
        self.git("add", "-A")
        counts = structure.scan(self.root, GROUPS).counts
        self.assertEqual(counts["seat-vendor"], dict.fromkeys([bridge, *roles], 2))
        self.assertEqual(counts["role-name"], dict.fromkeys([bridge, *seats], 2))
        self.assertEqual(counts["role-git"], dict.fromkeys([bridge, *seats], 1))
        self.assertEqual(counts["role-forge"], dict.fromkeys([bridge, *seats], 2))

    def test_bridge_ratchet_starts_from_measured_merge_base(self):
        path = "crates/bridge/src/lib.rs"
        before = 'const AGENT: &str = "codex";\n'
        self.git("checkout", "-q", "main")
        self.write(path, before)
        self.baseline(PARSER_ROWS, bridge=False)
        self.commit("bridge source before the ratchet")
        self.git("checkout", "-q", "-B", "change")

        self.baseline({**PARSER_ROWS, ("seat-vendor", path): (1, "existing runtime")})
        self.assertPasses()
        self.write(path, before + 'const OTHER: &str = "kimi";\n')
        self.baseline({**PARSER_ROWS, ("seat-vendor", path): (2, "two runtimes")})
        self.assertFails("seat-vendor: total 2 rises above 1")

    def test_empty_bridge_baseline_still_rejects_new_debt(self):
        path = "crates/bridge/src/lib.rs"
        self.write(path, 'fn run() { Command::new("git"); }\n')
        self.baseline({**PARSER_ROWS, ("role-git", path): (1, "git runner")})
        self.assertFails("role-git: total 1 rises above 0")

    def test_a_branch_predating_the_bridge_ratchet_must_update(self):
        self.git("checkout", "-q", "main")
        self.baseline(PARSER_ROWS, bridge=False)
        self.commit("before the bridge ratchet")
        self.git("branch", "-f", "change")
        self.baseline(PARSER_ROWS)
        self.commit("add the bridge ratchet to main")
        self.git("checkout", "-q", "change")
        self.baseline(PARSER_ROWS)
        self.assertFails("predates the bridge ratchet but main has it")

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

    def test_a_stale_branch_from_before_the_ratchet_is_not_judged_on_its_own_baseline(self):
        self.git("checkout", "-q", "main")
        self.git("rm", "-q", structure.BASELINE)
        self.commit("before the check")
        self.git("branch", "-f", "stale")
        self.baseline({
            ("link-header", "crates/gh/src/forge/a.rs"): (1, "parser a"),
            ("link-header", "crates/gh/src/forge/b.rs"): (1, "parser b"),
        })
        self.commit("the check lands")
        self.git("checkout", "-q", "stale")
        self.write("crates/gh/src/coord.rs", CLIENT)
        self.baseline({
            ("link-header", "crates/gh/src/forge/a.rs"): (1, "parser a"),
            ("link-header", "crates/gh/src/forge/b.rs"): (1, "parser b"),
            ("http-client", "crates/gh/src/coord.rs"): (1, "a client, baselined on a stale branch"),
        })
        errors = self.assertFails("predates the ratchet but main has it; update the branch onto main")
        self.assertEqual(len(errors), 1, errors)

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

    def test_a_grouped_glob_counts_each_target_module(self):
        self.write("crates/gh/src/bump.rs", "use crate::{gate::*, coord::Bar};\npub fn bump() {}\n")
        errors = self.assertFails(
            "release>gate: edge counted 1 with no baseline entry (crates/gh/src/bump->crates/gh/src/gate)",
            "release>coord: edge counted 1 with no baseline entry (crates/gh/src/bump->crates/gh/src/coord)",
        )
        self.assertEqual(len([error for error in errors if "edge counted" in error]), 2)

    def test_use_trees_always_move_the_cursor(self):
        for text, paths in [
            ("{gate::*, merge::Bar};", [["gate"], ["merge", "Bar"]]),
            ("{self, gate as coord, x::{y::*, z}}", [["self"], ["gate"], ["x", "y"], ["x", "z"]]),
            ("{::, ?, *}", [[], [], [], []]),
            ("{gate", [["gate"]]),
        ]:
            found, end = structure.use_tree(text, 0)
            self.assertEqual(found, paths, text)
            self.assertGreater(end, 0, text)

    def test_an_edge_from_forge_is_refused_once_none_is_baselined(self):
        self.write("crates/gh/src/forge/a.rs", PARSER + "pub fn bad() { crate::gate::gate(); }\n")
        self.assertFails("forge>gate: edge counted 1 with no baseline entry (crates/gh/src/forge->crates/gh/src/gate)")
        self.baseline({
            ("link-header", "crates/gh/src/forge/a.rs"): (1, "parser a"),
            ("link-header", "crates/gh/src/forge/b.rs"): (1, "parser b"),
            ("edge", "forge>gate"): (1, "back edge"),
        })
        self.assertFails("edge: total 1 rises above 0 at the merge base")

    def test_an_edge_from_release_is_refused_once_none_is_baselined(self):
        self.write("crates/gh/src/bump.rs", "pub fn bad() { crate::gate::gate(); }\n")
        self.assertFails("release>gate: edge counted 1 with no baseline entry (crates/gh/src/bump->crates/gh/src/gate)")
        self.baseline({
            ("link-header", "crates/gh/src/forge/a.rs"): (1, "parser a"),
            ("link-header", "crates/gh/src/forge/b.rs"): (1, "parser b"),
            ("edge", "release>gate"): (1, "back edge"),
        })
        self.assertFails("edge: total 1 rises above 0 at the merge base")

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

    def test_forge_crate_providers_and_gh_bounds_follow_crate1(self):
        self.write("crates/forge/src/lib.rs", "pub mod forge;\n")
        self.write(
            "crates/forge/src/forge.rs",
            "pub mod github;\n#[cfg(any(test, feature = \"test-util\"))]\npub mod fake;\n"
            "pub fn run<G: Gh>(_g: &G) {}\n",
        )
        self.write(
            "crates/forge/src/forge/github.rs",
            "pub fn f<G: Gh>(_g: &G) { let _ = ForgeProvider::Github; }\n",
        )
        self.write("crates/forge/src/forge/fake.rs", PARSER)
        self.assertPasses()



RECIPE = Path(__file__).resolve().parent.parent / "recipes" / "hgl-ai.toml"


class RecipeSkipTest(unittest.TestCase):
    """The recipe's `structure` step skips only a checkout from before the check."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        steps = tomllib.loads(RECIPE.read_text())["step"]
        self.run_script = next(step["run"] for step in steps if step["name"] == "structure")
        self.git("init", "-q", "-b", "main")
        self.write("recipes/hgl-ai.toml", "[[step]]\nname = 'fmt'\n")

    def tearDown(self):
        self.tmp.cleanup()

    def git(self, *args):
        subprocess.run(["git", "-C", str(self.root), *args], check=True, env=ENV, capture_output=True)

    def write(self, path, text):
        target = self.root / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text)

    def commit(self, message):
        self.git("add", "-A")
        self.git("commit", "-q", "--allow-empty", "-m", message)

    def step(self, **env):
        return subprocess.run(
            ["sh", "-c", self.run_script], cwd=self.root, env={**ENV, **env}, capture_output=True, text=True
        )

    def test_a_checkout_from_before_the_check_skips(self):
        self.commit("before the check")
        self.git("checkout", "-q", "-b", "old")
        self.commit("an old change")
        result = self.step()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("skipped: no structure check", result.stdout)

    def test_an_explicit_target_that_does_not_resolve_does_not_skip(self):
        self.commit("before the check")
        self.git("checkout", "-q", "-b", "old")
        self.commit("an old change")
        result = self.step(HGL_AI_STRUCTURE_BASE="origin/release")
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertNotIn("skipped", result.stdout)
        result = self.step(HGL_AI_STRUCTURE_BASE="main")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("skipped: no structure check", result.stdout)

    def test_deleting_the_checker_and_its_stanza_does_not_skip(self):
        self.write("ci/check-structure.py", "")
        self.write("recipes/hgl-ai.toml", "[[step]]\nname = 'structure'\n")
        self.commit("the check lands")
        self.git("checkout", "-q", "-b", "removes-it")
        (self.root / "ci/check-structure.py").unlink()
        self.write("recipes/hgl-ai.toml", "[[step]]\nname = 'fmt'\n")
        self.commit("remove the check")
        result = self.step()
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertNotIn("skipped", result.stdout)


if __name__ == "__main__":
    unittest.main()
