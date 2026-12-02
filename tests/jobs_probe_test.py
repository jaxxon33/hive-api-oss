"""Contract checks against the actual scheduler adapter; no production mutations."""
import importlib.util
from pathlib import Path
import unittest
import tempfile
import json
import time
import datetime as dt
from unittest.mock import patch
spec = importlib.util.spec_from_file_location("probe", Path(__file__).parents[1] / "src/jobs_probe.py")
probe = importlib.util.module_from_spec(spec)
spec.loader.exec_module(probe)

class ProbeTests(unittest.TestCase):
    def systemd(self, state, service):
        def fake(args):
            if "show" in args:
                return state if any(a.endswith(".timer") for a in args) else service
            return ""
        return patch.object(probe, "run", side_effect=fake)
    def test_failure_and_pause_preserve_last_result(self):
        timer = "LoadState=loaded\nActiveState=inactive\nUnitFileState=disabled\n"
        service = "LoadState=loaded\nActiveState=failed\nResult=exit-code\nExecMainCode=1\nExecMainStatus=1\nExecMainStartTimestamp=Wed 2026-10-28 23:00:00 UTC\nExecMainExitTimestamp=Wed 2026-10-28 23:00:01 UTC"
        with self.systemd(timer, service):
            value = probe.systemd({"unit":"health.timer"},False)
        self.assertFalse(value["enabled"])
        self.assertEqual(value["result"],"failed")
        self.assertIsNotNone(value["lastRunAt"])
        self.assertIsNone(value["nextRunAt"])
    def test_inconsistent_timer_state_cannot_confirm_pause(self):
        timer = "LoadState=loaded\nActiveState=active\nUnitFileState=disabled\n"
        with self.systemd(timer, "LoadState=loaded"):
            with self.assertRaises(RuntimeError):
                probe.systemd({"unit":"health.timer"},False)
    def test_unrun_timer_never_claims_success(self):
        timer = "LoadState=loaded\nActiveState=active\nUnitFileState=enabled\n"
        with self.systemd(timer,"LoadState=loaded\nResult=success\nExecMainCode=0\nExecMainStatus=0"):
            value=probe.systemd({"unit":"health.timer"},None)
        self.assertEqual(value["result"],"unknown")
    def test_cctv_control_waits_for_the_ten_second_heartbeat(self):
        with tempfile.TemporaryDirectory() as temp:
            folder=Path(temp)/"stills";folder.mkdir()
            status={"enabled":True,"result":"ok","collectedAtMs":time.time()*1000}
            (folder/"status.json").write_text(json.dumps(status))
            calls=[]
            def heartbeat(_):
                calls.append(1)
                if len(calls)==35:
                    status["enabled"]=False
                    (folder/"status.json").write_text(json.dumps(status))
            with patch.object(probe.time,"sleep",side_effect=heartbeat):
                result=probe.cctv({"path":temp,"unit":"stills"},False)
            self.assertFalse(result["enabled"])
            self.assertFalse(json.loads((folder/"enabled.json").read_text()))
            self.assertEqual(len(calls),35)
    def test_next_run_handles_months_and_years_on_long_running_hosts(self):
        for span, seconds in [("1month 1w 1d 11h 25min 32.8s", 2629800+604800+86400+39600+1500+32.8), ("1y 1month 2min", 31557600+2629800+120)]:
            timer="LoadState=loaded\nActiveState=active\nUnitFileState=enabled\nNextElapseUSecMonotonic="+span
            with self.systemd(timer,"LoadState=loaded"), patch.object(probe.time,"clock_gettime",return_value=seconds-60), patch.object(probe.time,"time",return_value=1793230000):
                value=probe.systemd({"unit":"health.timer"},None)
            expected=dt.datetime.fromtimestamp(1793230060,dt.timezone.utc).isoformat()
            self.assertEqual(value["nextRunAt"],expected,span)
    def test_missing_job_is_not_healthy(self):
        with self.systemd("LoadState=not-found","LoadState=loaded"):
            with self.assertRaises(RuntimeError):
                probe.systemd({"unit":"health.timer"},None)

if __name__ == "__main__": unittest.main()
