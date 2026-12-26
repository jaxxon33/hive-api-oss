#!/usr/bin/env python3
"""Pause bridge for explicitly installed, interval-only launchd agent jobs.
Install with: python3 launchd-job.py install <label>
The original script is backed up once and replaced atomically.
No existing script is modified until this explicit deployment command.
"""
import datetime as dt
import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import signal
import subprocess
import sys


def write(path, value):
    temp = path.with_suffix(".tmp")
    with open(temp, "w") as stream:
        json.dump(value, stream)
    os.chmod(temp, 0o600)
    os.replace(temp, path)


def install(label):
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{0,127}", label):
        raise RuntimeError("invalid label")
    home = Path.home()
    plist = home / "Library/LaunchAgents" / (label + ".plist")
    original = plistlib.loads(plist.read_bytes())
    if not isinstance(original.get("StartInterval"), int) or original.get("KeepAlive") or original.get("StartCalendarInterval"):
        raise RuntimeError("only interval-only jobs are supported")
    target = "gui/" + str(os.getuid()) + "/" + label
    state = subprocess.run(["launchctl", "print", target], capture_output=True, text=True)
    if "state = running" in state.stdout:
        raise RuntimeError("job is running; retry between runs")
    folder = home / ".local/state/hive-jobs" / label
    folder.mkdir(parents=True, exist_ok=True, mode=0o700)
    backup = folder / "original.plist"
    if backup.exists():
        raise RuntimeError("already prepared; inspect the saved original instead of overwriting it")
    shutil.copy2(plist, backup)
    runner = folder / "runner.py"
    shutil.copy2(__file__, runner)
    arguments = original.get("ProgramArguments")
    if not arguments or original.get("Program"):
        raise RuntimeError("expected ProgramArguments without Program")
    write(folder / "definition.json", {"args": arguments, "interval": original["StartInterval"]})
    if len(arguments) != 2 or arguments[0] not in ("/bin/sh", "/bin/bash"):
        raise RuntimeError("bridge supports a single shell script only")
    script = Path(arguments[1])
    text = script.read_text()
    if "$0" in text or "BASH_SOURCE" in text:
        raise RuntimeError("script depends on its location; review manually")
    saved_script = folder / "original.sh"
    shutil.copy2(script, saved_script)
    write(folder / "definition.json", {"args": [arguments[0], str(saved_script)], "script": str(script), "interval": original["StartInterval"]})
    # Atomic replacement: any running shell keeps its original open file.
    # The loaded launchd job stays intact and its next invocation sees the gate.
    import shlex
    wrapper = "#!/bin/sh\n# hive-jobs pause bridge\nexec /usr/bin/python3 " + shlex.quote(str(runner)) + " run " + shlex.quote(str(folder)) + "\n"
    temp = script.with_name(script.name + ".hive-tmp")
    temp.write_text(wrapper)
    shutil.copymode(script, temp)
    os.replace(temp, script)
    print("Installed pause bridge for " + label)


def run(folder):
    definition = json.loads((folder / "definition.json").read_text())
    flag = folder / "enabled.json"
    try:
        enabled = json.loads(flag.read_text()) is True
    except FileNotFoundError:
        enabled = True
    except Exception:
        enabled = False
    if not enabled:
        return 0
    now = dt.datetime.now(dt.timezone.utc)
    timeout = definition.get("timeout", max(300, definition["interval"] * 2))
    if type(timeout) is not int or timeout <= 0:
        raise ValueError("timeout must be a positive number of seconds")
    status = dict(result="running", lastRunAt=now.isoformat(), nextRunAt=None,
                  nextEligibleAt=(now + dt.timedelta(seconds=definition["interval"])).isoformat())
    write(folder / "status.json", status)
    try:
        # A job is a shell script. A timeout must also stop its foreground children.
        with subprocess.Popen(definition["args"], start_new_session=True) as child:
            try:
                rc = child.wait(timeout=timeout)
                status["result"] = "ok" if rc == 0 else "failed"
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                child.wait()
                status["result"] = "timeout"
                rc = 124
    except OSError:
        status["result"] = "failed"
        rc = 127
    # launchd's actual next firing is not exposed: don't claim a precise time.
    write(folder / "status.json", status)
    return rc


if __name__ == "__main__":
    if sys.argv[1] == "install":
        install(sys.argv[2])
    else:
        sys.exit(run(Path(sys.argv[2])))
