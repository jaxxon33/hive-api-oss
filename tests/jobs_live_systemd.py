"""Optional real user-manager smoke test. Creates/removes only a disposable job.
Run on a Linux host with a running systemd user manager: python3 tests/jobs_live_systemd.py
"""
import base64
import json
import os
from pathlib import Path
import subprocess
import sys
import time
unit = "sol-hive-jobs-smoke-" + str(os.getpid())
folder = Path.home() / ".config/systemd/user"
service = folder / (unit + ".service")
timer = folder / (unit + ".timer")
assert not service.exists() and not timer.exists(), "disposable job name already exists"
def ctl(*args):
    return subprocess.run(["systemctl","--user",*args],check=True,capture_output=True,text=True).stdout
job = dict(id="smoke", name="Disposable test",host="localhost",kind="systemd",unit=unit+".timer",schedule="test")
def probe(enabled=None):
    payload={"job":job}
    if enabled is not None: payload["enabled"]=enabled
    reply=subprocess.run([sys.executable,str(Path(__file__).parents[1]/"src/jobs_probe.py"),base64.b64encode(json.dumps(payload).encode()).decode()],check=True,capture_output=True,text=True)
    return json.loads(reply.stdout)
try:
    service.write_text("[Service]\nType=oneshot\nExecStart=/bin/sleep 5\n")
    timer.write_text("[Timer]\nOnActiveSec=1h\n[Install]\nWantedBy=timers.target\n")
    ctl("daemon-reload")
    enabled=probe(True)
    assert enabled["ok"] and enabled["enabled"] is True and enabled["result"] == "unknown", enabled
    ctl("start","--no-block",unit+".service")
    time.sleep(.2)
    paused=probe(False)
    assert paused["ok"] and paused["enabled"] is False and paused["result"] == "running",paused
    assert "activating" in ctl("show",unit+".service","-p","ActiveState"), "pause killed a running service"
    time.sleep(5)
    done=probe()
    assert done["result"] == "ok" and done["lastRunAt"] and done["enabled"] is False,done
    assert probe(True)["enabled"] is True
    print("Disposable timer passed: enable, paused while service continued, completed result, resume.")
finally:
    subprocess.run(["systemctl","--user","disable","--now",unit+".timer"],capture_output=True)
    subprocess.run(["systemctl","--user","stop",unit+".service"],capture_output=True)
    service.unlink(missing_ok=True);timer.unlink(missing_ok=True)
    ctl("daemon-reload")
