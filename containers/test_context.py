from pathlib import Path
import tempfile
import unittest

from containers.check_context import ROOT, copy_context, ignored, included_files, parse_rules


class ContextTest(unittest.TestCase):
    def test_directory_exception_also_matches_descendants(self):
        rules = parse_rules(["**", "!docs/"])
        self.assertFalse(ignored("docs/build.md", rules))
        self.assertFalse(ignored("docs/sub/nested.md", rules))

    def test_compile_inputs_survive_the_context_filter(self):
        files = set(included_files(ROOT))
        for path in ["Cargo.toml", "Cargo.lock", "crates/hgl-ai/src/cmd/backtest/replay.rs",
                     "crates/config/examples/install.toml",
                     "docs/roles.md", "containers/apt-install.sh", "packaging/hgl-approve-and-merge",
                     "skill/SKILL.md", "skill/controller-runbook.md"]:
            self.assertIn(path, files)
        for path in ["README.md", "docs/build.md", "containers/build.py"]:
            self.assertNotIn(path, files)

    def test_unrelated_direct_and_nested_files_are_excluded(self):
        rules = parse_rules((ROOT / "containers/context.ignore").read_text().splitlines())
        for path in ["docs/sub/nested.md", "containers/sub/file", "skill/other.md",
                     "skill/sub/file", "target/file", "node_modules/file",
                     "crates/foo/target/file", "crates/foo/node_modules/file",
                     "packaging/target/file", "packaging/node_modules/file"]:
            self.assertTrue(ignored(path, rules), path)
        for path in ["crates/foo/src/lib.rs", "packaging/sub/file"]:
            self.assertFalse(ignored(path, rules), path)

    def test_copy_context_contains_only_the_filtered_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            context = Path(tmp) / "context"
            context.mkdir()
            files = copy_context(ROOT, context)
            actual = sorted(str(path.relative_to(context)) for path in context.rglob("*")
                            if path.is_file() or path.is_symlink())
            self.assertEqual(actual, files)
            self.assertEqual((context / "docs/roles.md").read_text(), (ROOT / "docs/roles.md").read_text())

    def test_working_tree_files_are_used_without_the_git_index(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "containers").mkdir()
            (root / "containers/context.ignore").write_text(
                (ROOT / "containers/context.ignore").read_text())
            (root / "docs").mkdir()
            (root / "docs/roles.md").write_text("roles")
            (root / "docs/build.md").write_text("excluded")
            (root / "crates/new").mkdir(parents=True)
            (root / "crates/new/untracked.rs").write_text("included")
            (root / ".git").write_text("not part of the context")
            self.assertEqual(included_files(root), ["crates/new/untracked.rs", "docs/roles.md"])


if __name__ == "__main__":
    unittest.main()
