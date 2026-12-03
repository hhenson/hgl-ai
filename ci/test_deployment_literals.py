"""Exercise the deployment-literal guard on isolated source trees."""

import importlib.util
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SPEC = importlib.util.spec_from_file_location("deployment_literals", Path(__file__).with_name("check-deployment-literals.py"))
guard = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = guard
SPEC.loader.exec_module(guard)


class DeploymentLiteralTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        subprocess.run(["git", "init", "-q", self.root], check=True)

    def tearDown(self):
        self.tmp.cleanup()

    def write(self, path, text):
        target = self.root / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text)

    def check(self, *entries):
        lines = [f"{entry.path}\t{entry.literal}\t{entry.count}\t{entry.disposition}\t{entry.reason}" for entry in entries]
        self.write(guard.BASELINE, "\n".join(lines) + "\n")
        subprocess.run(["git", "-C", self.root, "add", "."], check=True)
        loaded = guard.load_baseline(self.root)
        errors, texts, found = guard.scan(self.root, loaded)
        errors.extend(guard.scan_generated(self.root, loaded, texts, found))
        return errors

    def entry(self, path, literal, count=1, disposition="deployment"):
        return guard.Entry(path, literal, count, disposition, "test-specific rationale")

    def test_rejects_each_new_deployment_literal_kind(self):
        self.write("src/input.rs", '''
            const URL: &str = "https://new.host/root";
            const OWNER: &str = "new-owner";
            const SEAT: &str = "w77";
            const PORT: u16 = 4999;
            const HOME: &str = "/home/newperson/project";
            const SSH: &str = "git@newhost";
            const LOCAL: &str = "localhost:4999";
            const MODEL: &str = "new-model-1";
            const MAC_HOME: &str = "/Library/new-role";
            const WIN_HOME: &str = r#"C:\\Users\\newperson"#;
        ''')
        self.write(".github/CODEOWNERS", "* @new-owner\n")
        errors = self.check()
        for literal in ("new.host", "new-owner", "w77", "4999", "/home/newperson/project", "newhost", "localhost:4999", "new-model-1", "/Library/new-role", "C:\\Users\\newperson"):
            self.assertTrue(any(repr(literal) in error and "new" in error for error in errors), (literal, errors))

    def test_rejects_an_additional_baselined_occurrence(self):
        self.write("src/input.rs", 'const A: &str = "github.com"; const B: &str = "github.com";')
        errors = self.check(self.entry("src/input.rs", "github.com"))
        self.assertEqual(len(errors), 1)
        self.assertIn("expected 1, found 2", errors[0])

    def test_requires_stale_entries_to_be_removed(self):
        self.write("src/input.rs", 'const A: &str = "configured";')
        errors = self.check(self.entry("src/input.rs", "github.com"))
        self.assertEqual(len(errors), 1)
        self.assertIn("expected 1, found 0", errors[0])

    def test_allows_scoped_examples_and_synthetic_fixtures(self):
        self.write("examples/deployment.toml", 'url = "https://production.com"\nowner = "real-owner"\n')
        self.write("src/fixtures/input.ts", 'const url = "https://production.com";')
        self.write("src/input.ts", 'const url = "https://fixture.example/root"; const home = "/home/example/project";')
        self.assertEqual(self.check(), [])

    def test_skips_inline_rust_tests_but_scans_embedded_regexes(self):
        self.write("src/input.rs", r'''
            const PATTERN: &str = r#"https://github\.com/"#;
            #[cfg(test)]
            mod tests {
                const UNBALANCED_BRACE: &str = "{";
                const CHARACTER: char = 'x';
                const URL: &str = "https://production.com";
                const SEAT: &str = "w88";
            }
        ''')
        errors = self.check()
        self.assertEqual(len(errors), 1)
        self.assertIn("github.com", errors[0])

    def test_generated_output_needs_source_or_reviewed_provenance(self):
        source = "crates/console/web/src/main.ts"
        self.write(source, 'export const base = "https://forge.deployment";')
        self.write("crates/console/web/dist/assets/main.js", 'const base="https://forge.deployment";const vendor="https://vendor.com";')
        errors = self.check(self.entry(source, "forge.deployment"))
        self.assertEqual(len(errors), 1)
        self.assertIn("no first-party source or reviewed provenance", errors[0])
        self.assertEqual(self.check(
            self.entry(source, "forge.deployment"),
            self.entry(guard.GENERATED, "vendor.com", disposition="provenance"),
        ), [])

    def test_protocol_baseline_requires_a_reason_and_known_disposition(self):
        self.write(guard.BASELINE, 'src/input.rs\tcontroller\t1\tother\tmissing known disposition\n')
        with self.assertRaisesRegex(ValueError, "invalid disposition"):
            guard.load_baseline(self.root)
        self.write(guard.BASELINE, 'src/input.rs\tcontroller\t1\tprotocol\t\n')
        with self.assertRaisesRegex(ValueError, "empty field"):
            guard.load_baseline(self.root)


if __name__ == "__main__":
    unittest.main()
