"""Exercise mirror fallback and pin failures without network access."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("apt-install.sh")


class AptInstallTest(unittest.TestCase):
    def run_install(self, scenario):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sources = root / "ubuntu.sources"
            sources.write_text("URIs: http://archive.ubuntu.com/ubuntu\nURIs: http://security.ubuntu.com/ubuntu\n")
            (root / "apt-get").write_text('''#!/bin/sh
printf '%s\\n' "$*" >> "$CALLS"
case "$SCENARIO:$*" in
  fallback:*update*) if ! grep -q azure "$APT_SOURCES"; then echo 'Unable to connect'; exit 1; fi;;
  outage:*update*) echo 'Unable to connect'; exit 1;;
  pin:*install*) echo "E: Version '0' for 'example' was not found"; exit 100;;
esac
''')
            (root / "sleep").write_text("#!/bin/sh\nexit 0\n")
            for name in ("apt-get", "sleep"):
                (root / name).chmod(0o755)
            env = os.environ | {"PATH": f"{root}:{os.environ['PATH']}", "APT_SOURCES": str(sources),
                                "CALLS": str(root / "calls"), "SCENARIO": scenario}
            result = subprocess.run(["sh", str(SCRIPT), "example=0"], env=env, text=True, capture_output=True)
            return result, (root / "calls").read_text(), sources.read_text()

    def test_fallback_keeps_pin(self):
        result, calls, sources = self.run_install("fallback")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(calls.count("update"), 4)
        self.assertIn("install -y --no-install-recommends example=0", calls)
        self.assertEqual(sources.count("http://azure.archive.ubuntu.com/ubuntu"), 2)

    def test_outage_reports_infrastructure(self):
        result, calls, _ = self.run_install("outage")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(calls.count("update"), 6)
        self.assertIn("Infrastructure failure", result.stderr)
        self.assertNotIn("install", calls)

    def test_missing_pin_is_not_called_an_outage(self):
        result, calls, _ = self.run_install("pin")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Pinned Ubuntu package unavailable", result.stderr)
        self.assertNotIn("Infrastructure failure", result.stderr)
        self.assertEqual(sum(" install " in line for line in calls.splitlines()), 1)


if __name__ == "__main__":
    unittest.main()
