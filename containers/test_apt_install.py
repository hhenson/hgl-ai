"""Exercise signed snapshot selection and failures without network access."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("apt-install.sh")
SNAPSHOT = "20261129T000000Z"


class AptInstallTest(unittest.TestCase):
    def run_install(self, scenario, uri="http://archive.ubuntu.com/ubuntu"):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sources = root / "ubuntu.sources"
            original = f"URIs: {uri}\nSigned-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg\n"
            sources.write_text(original)
            (root / "apt-get").write_text('''#!/bin/sh
printf '%s\\n' "$*" >> "$CALLS"
for arg in "$@"; do
    case "$arg" in Dir::Etc::sourcelist=*) cat "${arg#*=}" >> "$SEEN";; esac
done
case "$SCENARIO:$*" in
  outage:*update*) echo 'Unable to connect'; exit 1;;
  pin:*install*) echo "E: Version '0' for 'example' was not found"; exit 100;;
esac
''')
            (root / "sleep").write_text("#!/bin/sh\nexit 0\n")
            for name in ("apt-get", "sleep"):
                (root / name).chmod(0o755)
            env = os.environ | {"PATH": f"{root}:{os.environ['PATH']}", "APT_SOURCES": str(sources),
                                "CALLS": str(root / "calls"), "SEEN": str(root / "seen"), "SCENARIO": scenario}
            result = subprocess.run(["sh", str(SCRIPT), SNAPSHOT, "example=0"], env=env, text=True, capture_output=True)
            return result, (root / "calls").read_text() if (root / "calls").exists() else "", (root / "seen").read_text() if (root / "seen").exists() else "", sources.read_text(), original

    def test_snapshot_keeps_pin_and_sources(self):
        for uri in ("http://archive.ubuntu.com/ubuntu", "http://ports.ubuntu.com/ubuntu-ports"):
            with self.subTest(uri=uri):
                result, calls, seen, sources, original = self.run_install("ok", uri)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("install -y --no-install-recommends example=0", calls)
                self.assertIn(f"https://snapshot.ubuntu.com/ubuntu/{SNAPSHOT}", seen)
                self.assertIn("Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg", seen)
                self.assertEqual(sources, original)

    def test_outage_reports_source(self):
        result, calls, _, sources, original = self.run_install("outage")
        self.assertEqual(calls.count("update"), 3)
        self.assertIn("Infrastructure failure", result.stderr)
        self.assertIn(SNAPSHOT, result.stderr)
        self.assertEqual(sources, original)

    def test_missing_pin_is_not_called_an_outage(self):
        result, calls, _, _, _ = self.run_install("pin")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Pinned package unavailable", result.stderr)
        self.assertNotIn("Infrastructure failure", result.stderr)
        self.assertEqual(sum(" install " in line for line in calls.splitlines()), 1)

    def test_unknown_source_is_rejected(self):
        result, calls, _, sources, original = self.run_install("ok", "http://unrecognized.invalid/ubuntu")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(calls, "")
        self.assertEqual(sources, original)


if __name__ == "__main__":
    unittest.main()
