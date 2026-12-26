import json
from pathlib import Path
import runpy
import tempfile
import unittest

run = runpy.run_path(str(Path(__file__).with_name("launchd-job.py")))["run"]


class JobTests(unittest.TestCase):
    def check_job(self, args, expected_code, expected_status):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "definition.json").write_text(json.dumps(
                dict(args=args, interval=60, timeout=2)))
            self.assertEqual(run(root), expected_code)
            status = json.loads((root / "status.json").read_text())
            self.assertEqual(status["result"], expected_status)
            self.assertIsNone(status["nextRunAt"])

    def test_timeout(self):
        self.check_job(["/bin/sh", "-c", "sleep 5; echo late"], 124, "timeout")

    def test_completion(self):
        self.check_job(["/bin/sh", "-c", "exit 0"], 0, "ok")
        self.check_job(["/bin/sh", "-c", "exit 3"], 3, "failed")
        self.check_job(["/missing/job"], 127, "failed")
