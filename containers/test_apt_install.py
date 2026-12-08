"""Exercise apt source selection and failures without network access."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).with_name("apt-install.sh")
SNAPSHOT = "20261129T000000Z"


class AptInstallTest(unittest.TestCase):
    def run_install(self, scenario, uri="http://archive.ubuntu.com/ubuntu", timestamp=SNAPSHOT, mirrors=None):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sources = root / "ubuntu.sources"
            original = f"URIs: {uri}\nSuites: resolute resolute-updates\nSigned-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg\n"
            sources.write_text(original)
            (root / "apt-helper").write_text('''#!/bin/sh
printf '%s\\n' "$*" >> "$PROBES"
case "$SCENARIO" in
  skip|outage|outage-pin) exit 1;;
  recover) [ "$(wc -l < "$PROBES")" -ge 2 ] || exit 1;;
esac
''')
            (root / "apt-get").write_text('''#!/bin/sh
for arg in "$@"; do
    case "$arg" in Dir::Etc::sourcelist=*) sourcefile=${arg#*=};; esac
done
uri=$(sed -n 's/^URIs: //p' "$sourcefile")
printf '%s %s\\n' "$uri" "$*" >> "$CALLS"
cat "$sourcefile" >> "$SEEN"
case "$SCENARIO:$uri:$*" in
  outage:*) echo '503 Service Unavailable'; exit 100;;
  outage-pin:*:*install*) echo "E: Version '0' for 'example' was not found"; exit 100;;
  down:*) echo 'Unable to connect'; exit 100;;
  skip:http://azure.archive.ubuntu.com/*:*update*) echo 'Unable to connect'; exit 100;;
  pin:*) case "$*" in *install*) echo "E: Version '0' for 'example' was not found"; exit 100;; esac;;
  stale:https://snapshot.ubuntu.com/*:*install*) echo "E: Version '0' for 'example' was not found"; exit 100;;
esac
case "$*" in
  *--simulate*)
    case "$SCENARIO" in
      transitive-version) printf '%s\\n' 'Inst example (0 archive [amd64])' 'Inst transitive (2 archive [amd64])';;
      transitive-package) printf '%s\\n' 'Inst example (0 archive [amd64])' 'Inst replacement (1 archive [amd64])';;
      *) printf '%s\\n' 'Inst example (0 archive [amd64])' 'Inst transitive [0] (1 archive [amd64])' 'Conf example (0 archive [amd64])';;
    esac
    exit 0;;
esac
''')
            (root / "timeout").write_text("#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"$LIMITS\"\nshift\nexec \"$@\"\n")
            (root / "sleep").write_text("#!/bin/sh\nprintf 'sleep %s\\n' \"$*\" >> \"$PROBES\"\n")
            for name in ("apt-get", "apt-helper", "timeout", "sleep"):
                (root / name).chmod(0o755)
            env = os.environ | {"PATH": f"{root}:{os.environ['PATH']}", "APT_SOURCES": str(sources),
                                "APT_HELPER": str(root / "apt-helper"), "CALLS": str(root / "calls"),
                                "SEEN": str(root / "seen"), "PROBES": str(root / "probes"),
                                "LIMITS": str(root / "limits"), "SCENARIO": scenario,
                                "APT_PLAN": "example=0 transitive=1"}
            env.update(mirrors or {
                "APT_SNAPSHOT_BASE": "https://snapshot.ubuntu.com/ubuntu",
                "APT_ARCHIVE_ORIGINS": "archive.ubuntu.com/ubuntu security.ubuntu.com/ubuntu",
                "APT_PORTS_ORIGINS": "ports.ubuntu.com/ubuntu-ports",
                "APT_ARCHIVE_MIRRORS": "http://azure.archive.ubuntu.com/ubuntu http://archive.ubuntu.com/ubuntu",
                "APT_PORTS_MIRRORS": "http://ports.ubuntu.com/ubuntu-ports",
            })
            result = subprocess.run(["sh", str(SCRIPT), timestamp, "example=0"], env=env, text=True, capture_output=True)
            read = lambda name: (root / name).read_text() if (root / name).exists() else ""
            return result, read("calls"), read("seen"), read("probes") + "\nLIMITS:" + read("limits"), sources.read_text(), original

    def test_custom_origins_and_no_mixed_families(self):
        profile = {"APT_SNAPSHOT_BASE": "https://snapshot.example/ubuntu",
                   "APT_ARCHIVE_ORIGINS": "base.example/archive",
                   "APT_PORTS_ORIGINS": "base.example/ports",
                   "APT_ARCHIVE_MIRRORS": "https://mirror.example/archives",
                   "APT_PORTS_MIRRORS": "https://mirror.example/ports"}
        result, calls, _, _, _, _ = self.run_install("down", "https://base.example/archive", mirrors=profile)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual([line.split()[0] for line in calls.splitlines()],
                         [f"https://snapshot.example/ubuntu/{SNAPSHOT}", "https://mirror.example/archives"])
        for extra in (" https://base.example/ports", "\n https://unknown.example/archive"):
            result, calls, _, _, _, _ = self.run_install("ok", "https://base.example/archive" + extra, mirrors=profile)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(calls, "")

    def test_snapshot_keeps_pin_and_sources_on_both_architectures(self):
        snapshot_uri = f"https://snapshot.ubuntu.com/ubuntu/{SNAPSHOT}"
        for uri in (
            "http://archive.ubuntu.com/ubuntu",
            "http://archive.ubuntu.com/ubuntu/",
            "https://archive.ubuntu.com/ubuntu",
            "http://security.ubuntu.com/ubuntu",
            "http://security.ubuntu.com/ubuntu/",
            "https://security.ubuntu.com/ubuntu",
            "http://ports.ubuntu.com/ubuntu-ports",
            "https://ports.ubuntu.com/ubuntu-ports",
        ):
            with self.subTest(uri=uri):
                result, calls, seen, probes, sources, original = self.run_install("ok", uri)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("install -y --no-install-recommends example=0", calls)
                self.assertIn(f"URIs: {snapshot_uri}\n", seen)
                self.assertNotIn(uri, seen)
                self.assertIn("Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg", seen)
                self.assertIn("Acquire::https::Timeout=10", probes)
                self.assertIn("LIMITS:15\n180\n1800\n1800\n", probes)
                self.assertEqual(sources, original)

    def test_mirrors_follow_the_image_sources_with_bounded_apt(self):
        snapshot = f"https://snapshot.ubuntu.com/ubuntu/{SNAPSHOT}"
        archive_fallbacks = (
            [snapshot, "http://azure.archive.ubuntu.com/ubuntu", "http://archive.ubuntu.com/ubuntu"],
            "15\n180\n45\n45\n",
        )
        ports_fallbacks = ([snapshot, "http://ports.ubuntu.com/ubuntu-ports"], "15\n180\n45\n")
        cases = {
            "http://archive.ubuntu.com/ubuntu": archive_fallbacks,
            "https://archive.ubuntu.com/ubuntu": archive_fallbacks,
            "http://security.ubuntu.com/ubuntu": archive_fallbacks,
            "https://security.ubuntu.com/ubuntu": archive_fallbacks,
            "http://ports.ubuntu.com/ubuntu-ports": ports_fallbacks,
            "https://ports.ubuntu.com/ubuntu-ports": ports_fallbacks,
        }
        for uri, (expected, limits) in cases.items():
            with self.subTest(uri=uri):
                result, calls, seen, probes, sources, original = self.run_install("down", uri)
                self.assertNotEqual(result.returncode, 0)
                lines = calls.splitlines()
                self.assertEqual([line.split()[0] for line in lines], expected)
                for selected in expected:
                    self.assertIn(f"URIs: {selected}\n", seen)
                if uri not in expected:
                    self.assertNotIn(uri, seen)
                self.assertTrue(probes.endswith("LIMITS:" + limits), probes)
                for line in lines:
                    self.assertIn("Acquire::http::Timeout=10", line)
                    self.assertIn("Acquire::https::Timeout=10", line)
                    self.assertIn("Acquire::Retries=1", line)
                self.assertEqual(sources, original)

    def test_transient_probe_failure_recovers_with_the_exact_pin(self):
        result, calls, seen, probes, sources, original = self.run_install("recover")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(probes.count("download-file"), 2, probes)
        self.assertIn("sleep 5", probes)
        self.assertNotIn("azure.archive.ubuntu.com", calls)
        self.assertIn("install -y --no-install-recommends example=0", calls)
        self.assertIn(f"https://snapshot.ubuntu.com/ubuntu/{SNAPSHOT}", seen)
        self.assertEqual(sources, original)

    def test_failed_probe_skips_snapshot_after_bounded_retries(self):
        result, calls, _, probes, _, _ = self.run_install("skip")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(probes.count("download-file"), 3, probes)
        self.assertIn("sleep 5", probes)
        self.assertIn("sleep 10", probes)
        self.assertNotIn("snapshot.ubuntu.com/ubuntu/", calls)
        self.assertIn("http://azure.archive.ubuntu.com/ubuntu", calls)
        self.assertIn("http://archive.ubuntu.com/ubuntu", calls)

    def test_sustained_probe_outage_does_not_relax_missing_pins(self):
        result, calls, _, probes, _, _ = self.run_install("outage-pin")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(probes.count("download-file"), 3, probes)
        self.assertEqual(calls.count("--simulate install --no-install-recommends example=0"), 2, calls)
        self.assertNotIn("install -y", calls)
        self.assertNotIn("snapshot.ubuntu.com/ubuntu/", calls)
        self.assertIn("Pinned Ubuntu package unavailable", result.stderr)

    def test_stale_pin_falls_back(self):
        result, calls, _, _, _, _ = self.run_install("stale")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Pinned package missing from snapshot", result.stderr)
        self.assertIn("http://azure.archive.ubuntu.com/ubuntu", calls)
        self.assertEqual(calls.count("--simulate install --no-install-recommends example=0"), 2)
        self.assertEqual(calls.count("install -y --no-install-recommends example=0"), 1)

    def test_transitive_drift_fails_before_install_and_exact_plan_passes(self):
        for scenario in ("transitive-version", "transitive-package"):
            with self.subTest(scenario=scenario):
                result, calls, _, _, _, _ = self.run_install(scenario)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("apt plan from snapshot differs", result.stderr)
                self.assertIn("nothing installed", result.stderr)
                self.assertNotIn("install -y", calls)
                self.assertNotIn("azure.archive.ubuntu.com", calls)
        result, calls, _, _, _, _ = self.run_install("ok")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("install -y --no-install-recommends example=0", calls)

    def test_outage_and_missing_pin_are_distinct(self):
        result, calls, _, _, _, _ = self.run_install("outage")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(len(calls.splitlines()), 2)
        self.assertIn("All Ubuntu sources unreachable (infrastructure)", result.stderr)
        result, calls, _, _, _, _ = self.run_install("pin")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Pinned Ubuntu package unavailable", result.stderr)
        self.assertNotIn("(infrastructure)", result.stderr)
        self.assertEqual(calls.count("example=0"), 3)

    def test_invalid_timestamp_and_unknown_source_are_rejected(self):
        for timestamp in ("abcdefghTabcdefZ", "20261129T000000Zx", "20261129T00000/Z"):
            result, calls, _, probes, _, _ = self.run_install("ok", timestamp=timestamp)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(calls + probes, "\nLIMITS:")
        result, calls, _, probes, sources, original = self.run_install("ok", "http://unrecognized.invalid/ubuntu")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(calls + probes, "\nLIMITS:")
        self.assertEqual(sources, original)


if __name__ == "__main__":
    unittest.main()
