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
        errors, found = guard.scan(self.root, loaded)
        errors.extend(guard.scan_generated(self.root, loaded, found))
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

    def test_rust_cfg_masking_preserves_production_item_boundaries(self):
        self.write("src/input.rs", r'''
            struct Fields {
                #[cfg(test)]
                fixture: String,
            }
            #[cfg(test)]
            use std::path::Path;
            #[cfg(test)]
            mod external;
            #[cfg(test)]
            fn statement_fixture() {
                #[cfg(test)]
                let url = "https://statement-only.com";
            }
            const RAW: &str = r#"
#[cfg(test)]
mod not_an_attribute { }
"#;
            #[cfg(test)]
            mod tests {
                const UNBALANCED_BRACE: &str = "{";
                const URL: &str = "https://test-only.com";
            }
            #[cfg(all(test, feature = "integration-tests"))]
            mod integration {
                const URL: &str = "https://compound-only.com";
            }
            fn production() {
                let url = "https://production.com";
            }
        ''')
        errors = self.check()
        self.assertEqual(len(errors), 1, errors)
        self.assertIn("production.com", errors[0])

    def test_rust_cfg_nested_delimiters_and_enclosing_braces(self):
        self.write("src/input.rs", r'''
            struct TrailingField {
                #[cfg(test)]
                fixture: String
            }
            fn production_after_field() { let url = "https://production-field.com"; }
            fn arm(value: Option<u8>) {
                match value {
                    _ => { let url = "https://production-arm-body.com"; },
                    #[cfg(test)]
                    None => ()
                }
            }
            fn production_after_arm() { let url = "https://production-arm.com"; }
            fn statement(value: bool) {
                if value {
                    #[cfg(test)]
                    return ()
                }
            }
            fn production_after_statement() { let url = "https://production-statement.com"; }
            #[cfg(test)]
            fn helper<A, B>(a: A, b: B)
            where
                A: Clone,
                B: Clone,
            {
                let url = "https://helper-only.com";
            }
            #[cfg(test)]
            #[allow(dead_code, unused_imports)]
            mod stacked {
                const URL: &str = "https://stacked-only.com";
            }
            #[cfg(all(test, not(windows)))]
            mod nested {
                const URL: &str = "https://nested-only.com";
            }
            #[cfg(all(not(test), windows))]
            mod production_cfg {
                const URL: &str = "https://production-not-test.com";
            }
            #[cfg(any(test, feature = "optional"))]
            mod optionally_production {
                const URL: &str = "https://production-any.com";
            }
        ''')
        errors = self.check()
        expected = {"production-field.com", "production-arm-body.com", "production-arm.com", "production-statement.com", "production-not-test.com", "production-any.com"}
        self.assertEqual({literal for literal in expected if any(literal in error for error in errors)}, expected, errors)
        self.assertEqual(len(errors), len(expected), errors)

    def test_rust_construct_boundaries_review_5933(self):
        self.write("src/input.rs", r'''
            #[cfg(test)]
            use crate::somewhere;
            fn production_somewhere() { let url = "https://production-somewhere.com"; }
            #[cfg(test)]
            type Alias<T> where T: Clone = Vec<T>;
            fn production_alias() { let url = "https://production-alias.com"; }
            #[cfg(test)]
            struct Wrap<T>(T) where T: Clone;
            fn production_wrap() { let url = "https://production-wrap.com"; }
            fn delimiters(value: bool) {
                if check(1, #[cfg(test)] 2) {
                    let url = "https://production-rparen.com";
                }
                for x in ["a", #[cfg(test)] "b"] {
                    let url = "https://production-rbracket.com";
                }
            }
            #[cfg(test)]
            const MASK: u32 = 1<<4;
            #[cfg(test)]
            const CMP: bool = a<b;
            fn production_expressions() { let url = "https://production-expressions.com"; }
            #[cfg(test)]
            fn multiline<
                A,
                B,
            >(a: A, b: B) {
                let url = "https://multiline-only.com";
            }
            fn conditional(value: bool) {
                #[cfg(test)]
                let applied = if value {
                    "https://if-only.com"
                } else {
                    "https://else-only.com"
                };
            }
            fn production_else() { let url = "https://production-else.com"; }
        ''')
        errors = self.check()
        expected = {
            "production-somewhere.com", "production-alias.com", "production-wrap.com",
            "production-rparen.com", "production-rbracket.com", "production-expressions.com",
            "production-else.com",
        }
        self.assertEqual({literal for literal in expected if any(literal in error for error in errors)}, expected, errors)
        self.assertEqual(len(errors), len(expected), errors)

    def test_counts_classified_occurrences_case_insensitively_for_hosts(self):
        self.write("src/input.rs", '// controller\nconst A: &str = "github.com"; const B: &str = "https://GitHub.com/b";')
        errors = self.check(self.entry("src/input.rs", "github.com"))
        self.assertEqual(len(errors), 1)
        self.assertIn("expected 1, found 2", errors[0])
        self.write("src/input.rs", '// controller\nconst ROUTE: &str = "controller";')
        self.assertEqual(self.check(self.entry("src/input.rs", "controller", disposition="protocol")), [])

    def test_generated_host_counts_use_the_same_canonical_occurrences(self):
        self.write(
            "crates/console/web/dist/assets/main.js",
            'const a="https://github.com/syntax-tree/x";const b="https://GitHub.com/other/y";',
        )
        errors = self.check(self.entry(guard.GENERATED, "github.com", disposition="provenance"))
        self.assertEqual(len(errors), 1)
        self.assertIn("expected 1, found 2", errors[0])

    def test_interpolated_real_homes_and_escaped_windows_homes_are_not_synthetic(self):
        self.write("src/input.rs", r'''
            const A: &str = "/home/alice/{repo}";
            const B: &str = "/var/lib/hgl-ai/$USER";
            const C: &str = "~/.config/hgl-ai/${FILE}";
            const D: &str = "C:\\Users\\alice\\project";
            const E: &str = "/Users/$name/project";
            const F: &str = "/Library/$name";
            const G: &str = "~/{}";
            const H: &str = "/home/alice-$ID/repo";
        ''')
        errors = self.check()
        for literal in ("/home/alice/{repo}", "/var/lib/hgl-ai/$USER", "~/.config/hgl-ai/${FILE}", r"C:\Users\alice\project", "/home/alice-$ID/repo"):
            self.assertTrue(any(repr(literal) in error for error in errors), (literal, errors))
        for placeholder in ("/Users/$name", "/Library/$name", "~/{}",):
            self.assertFalse(any(placeholder in error for error in errors), (placeholder, errors))

    def test_production_ci_and_container_files_are_selected(self):
        self.assertTrue(guard.selected("crates/install/src/client/podman.container"))
        self.assertTrue(guard.selected("ci/test-workspace.py"))
        self.assertTrue(guard.selected("ci/test-release.sh"))
        self.assertFalse(guard.selected("containers/test_apt_install.py"))
        self.write("crates/install/src/client/podman.container", 'Volume=x:/var/lib/hgl-builder:rw\n')
        self.write("ci/test-workspace.py", 'OWNER = "new-owner"\n')
        errors = self.check()
        self.assertTrue(any("/var/lib/hgl-builder" in error for error in errors), errors)
        self.assertTrue(any("new-owner" in error for error in errors), errors)

    def test_audited_literals_are_detected_after_their_baseline_retirement(self):
        literals = ("hgl-lander", "_hgl-bot", "io.github.hhenson.hgl-ai", "hgl-compiler", "claude-opus-5-5", "bridge@hgl-ai.invalid")
        self.write("src/other.rs", "const VALUES: &[&str] = &[" + ",".join(f'"{value}"' for value in literals) + "];")
        errors = self.check()
        for literal in literals:
            self.assertTrue(any(repr(literal) in error for error in errors), (literal, errors))
        entries = [self.entry("src/other.rs", literal) for literal in (*literals, "hhenson")]
        self.assertEqual(self.check(*entries), [])
        self.assertEqual(len(self.check()), len(entries))

    def test_protocol_baseline_requires_a_reason_and_known_disposition(self):
        self.write(guard.BASELINE, 'src/input.rs\tcontroller\t1\tother\tmissing known disposition\n')
        with self.assertRaisesRegex(ValueError, "invalid disposition"):
            guard.load_baseline(self.root)
        self.write(guard.BASELINE, 'src/input.rs\tcontroller\t1\tprotocol\t\n')
        with self.assertRaisesRegex(ValueError, "empty field"):
            guard.load_baseline(self.root)
        self.write(guard.BASELINE, f'{guard.GENERATED}\tgithub.com\t1\tdeployment\tinvalid generated deployment entry\n')
        with self.assertRaisesRegex(ValueError, "generated entries require provenance"):
            guard.load_baseline(self.root)


if __name__ == "__main__":
    unittest.main()
