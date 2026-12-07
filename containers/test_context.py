from pathlib import Path
import tempfile
import unittest

from containers.check_context import ROOT, copy_context, included_files


class ContextTest(unittest.TestCase):
    def test_compile_inputs_survive_the_context_filter(self):
        files = set(included_files(ROOT))
        for path in ["Cargo.toml", "Cargo.lock", "crates/hgl-ai/src/cmd/backtest/replay.rs",
                     "docs/roles.md", "packaging/hgl-approve-and-merge", "skill/SKILL.md"]:
            self.assertIn(path, files)
        for path in ["README.md", "docs/build.md", "containers/build.py"]:
            self.assertNotIn(path, files)

    def test_copy_context_contains_only_the_filtered_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            context = Path(tmp) / "context"
            context.mkdir()
            files = copy_context(ROOT, context)
            actual = sorted(str(path.relative_to(context)) for path in context.rglob("*") if path.is_file())
            self.assertEqual(actual, files)
            self.assertEqual((context / "docs/roles.md").read_text(), (ROOT / "docs/roles.md").read_text())


if __name__ == "__main__":
    unittest.main()
