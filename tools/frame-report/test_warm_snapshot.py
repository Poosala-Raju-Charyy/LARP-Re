import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import warm_snapshot


@unittest.skipUnless(os.name == "posix", "requires POSIX")
class WarmSnapshotTests(unittest.TestCase):
    def test_prepares_once_for_concurrent_launches_and_reuses_across_runs(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            prepare = (
                "from pathlib import Path; import sys, time; "
                "p = Path(sys.argv[1]); p.mkdir(); time.sleep(0.15); "
                "(p / 'blob').write_text('warm'); "
                "Path(sys.argv[2]).open('a').write('prepared\\n'); print('preparation log')"
            )
            launch = (
                "from pathlib import Path; import sys; "
                "print((Path(sys.argv[1]) / 'blob').read_text(), *sys.argv[2:])"
            )
            config = root / "snapshot.json"
            config.write_text(json.dumps({
                "snapshot": "cache",
                "prepare": [sys.executable, "-c", prepare, "{snapshot}", str(root / "calls")],
                "launch": [sys.executable, "-c", launch, "{snapshot}"],
            }), encoding="utf-8")
            invoke = [sys.executable, warm_snapshot.__file__, str(config)]

            with subprocess.Popen(invoke + ["baseline"], stdout=subprocess.PIPE,
                                  stderr=subprocess.PIPE, text=True) as first:
                with subprocess.Popen(invoke + ["candidate"], stdout=subprocess.PIPE,
                                      stderr=subprocess.PIPE, text=True) as second:
                    first_output, first_log = first.communicate(timeout=10)
                    second_output, second_log = second.communicate(timeout=10)
                    self.assertEqual(first_output.strip(), "warm baseline")
                    self.assertEqual(second_output.strip(), "warm candidate")
                    self.assertEqual((first_log + second_log).strip(), "preparation log")
                    self.assertEqual((first.returncode, second.returncode), (0, 0))
            repeated = subprocess.run(invoke + ["again"], check=True, capture_output=True,
                                      text=True, timeout=10)
            self.assertEqual(repeated.stdout.strip(), "warm again")
            self.assertEqual((root / "calls").read_text().splitlines(), ["prepared"])

    def test_failed_preparation_never_publishes_partial_snapshot(self):
        with tempfile.TemporaryDirectory() as tmp:
            snapshot = Path(tmp) / "cache"
            write = ("from pathlib import Path; import sys; p = Path(sys.argv[1]); "
                     "p.mkdir(); (p / 'blob').write_text('warm')")
            with self.assertRaises(subprocess.CalledProcessError):
                warm_snapshot.prepare_snapshot(
                    snapshot, [sys.executable, "-c", write + "; sys.exit(1)", "{snapshot}"],
                )
            self.assertFalse(snapshot.exists())
            warm_snapshot.prepare_snapshot(snapshot, [sys.executable, "-c", write, "{snapshot}"])
            self.assertEqual((snapshot / "blob").read_text(), "warm")

    def test_rejects_snapshot_in_checkout(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / ".larp-root").touch()
            with self.assertRaisesRegex(ValueError, "outside the LARP checkout"):
                warm_snapshot.prepare_snapshot(root / "cache", [])
            self.assertFalse((root / "cache").exists())
