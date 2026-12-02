"""Fixed SSH probe. Input is a base64 JSON definition from the server allowlist.
No shell execution and no credentials returned. Pausing never stops a running service.
"""
import base64
import datetime as dt
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time


def run(args):
    result = subprocess.run(args, capture_output=True, text=True, timeout=8,
                            env={**os.environ, "LC_ALL": "C", "TZ": "UTC"})
    if result.returncode:
        raise RuntimeError("scheduler refused or is unavailable")
    return result.stdout


def properties(text):
    return dict(line.split("=", 1) for line in text.splitlines() if "=" in line)


def timestamp(value):
    if not value or value in ("n/a", "0"):
        return None
    try:
        return dt.datetime.strptime(value, "%a %Y-%m-%d %H:%M:%S %Z").replace(tzinfo=dt.timezone.utc).isoformat()
    except ValueError:
        return None


def journal_result(job):
    unit = job["unit"][:-6] + ".service"
    field = "USER_UNIT" if job.get("user", True) else "UNIT"
    args = ["journalctl"] + (["--user"] if job.get("user", True) else [])
    try:
        lines = run(args + ["--no-pager", "-o", "json", "-n", "30", field + "=" + unit, "_COMM=systemd"])
        events = [json.loads(line) for line in lines.splitlines() if line.startswith("{")]
        starts = [e for e in events if e.get("MESSAGE_ID") == "7d4958e842da4a758f6c1cdc7b36dcc5"]
        if not starts:
            return None
        start = starts[-1]
        invocation = start.get("USER_INVOCATION_ID", start.get("INVOCATION_ID"))
        if not invocation:
            return None
        batch = [e for e in events if e.get("USER_INVOCATION_ID", e.get("INVOCATION_ID")) == invocation]
        result = "unknown"
        for event in batch:
            if event.get("UNIT_RESULT") and event["UNIT_RESULT"] != "success":
                result = "failed"
            if event.get("JOB_TYPE") == "start" and "JOB_RESULT" in event:
                result = "ok" if event["JOB_RESULT"] == "done" else "failed"
        started = dt.datetime.fromtimestamp(int(start["__REALTIME_TIMESTAMP"]) / 1_000_000, dt.timezone.utc).isoformat()
        return result, started
    except Exception:
        return None


def systemd(job, enabled):
    args = ["systemctl"] + (["--user"] if job.get("user", True) else [])
    unit = job["unit"]
    if enabled is not None:
        # Stop only the timer: an already running service is allowed to finish.
        run(args + ["enable" if enabled else "disable", "--now", unit])
    timer = properties(run(args + ["show", unit, "--no-pager",
        "-p", "LoadState", "-p", "ActiveState", "-p", "UnitFileState", "-p", "NextElapseUSecRealtime",
        "-p", "NextElapseUSecMonotonic", "-p", "TimersMonotonic", "-p", "LastTriggerUSec"]))
    service = properties(run(args + ["show", unit[:-6] + ".service", "--no-pager",
        "-p", "LoadState", "-p", "Type", "-p", "SubState", "-p", "ActiveState", "-p", "Result", "-p", "ExecMainCode", "-p", "ExecMainStatus",
        "-p", "ExecMainStartTimestamp", "-p", "ExecMainExitTimestamp"]))
    if timer.get("LoadState") != "loaded" or service.get("LoadState") != "loaded":
        raise RuntimeError("job is not installed")
    active = timer.get("ActiveState") in ("active", "activating")
    persistent = timer.get("UnitFileState") in ("enabled", "enabled-runtime")
    observed = active if active == persistent else None
    if job.get("trigger"):
        trigger = properties(run(args + ["show", job["trigger"], "-p", "LoadState", "-p", "ActiveState", "-p", "UnitFileState"]))
        if trigger.get("LoadState") != "loaded":
            observed = None
        else:
            path_active = trigger.get("ActiveState") in ("active", "activating")
            path_persistent = trigger.get("UnitFileState") in ("enabled", "enabled-runtime")
            path_state = path_active if path_active == path_persistent else None
            observed = True if (observed is True or path_state is True) else False if observed is False and path_state is False else None
    if enabled is not None and (observed != enabled or (not enabled and (active or persistent))):
        raise RuntimeError("schedule change was not confirmed; refresh before retrying")
    started = timestamp(service.get("ExecMainStartTimestamp"))
    ended = timestamp(service.get("ExecMainExitTimestamp"))
    running = service.get("ActiveState") in ("active", "activating", "reloading") and service.get("SubState") != "exited"
    result = "running" if running else "unknown" if not started else (
        "ok" if ended and service.get("Result") == "success" and service.get("ExecMainCode") == "1"
        and service.get("ExecMainStatus") == "0" else "failed")
    if not started and not running and service.get("Type") == "oneshot":
        previous = journal_result(job)
        if previous:
            result, started = previous
    next_at = timestamp(timer.get("NextElapseUSecRealtime")) if active else None
    if active and not next_at:
        value = timer.get("NextElapseUSecMonotonic", "")
        try:
            # systemctl formats monotonic times as durations (e.g. "2h 4min 1s").
            units = {"us": 1e-6, "ms": 1e-3, "s": 1, "min": 60, "h": 3600, "d": 86400, "w": 604800, "month": 2629800, "y": 31557600}
            parts = re.findall(r"([0-9.]+)(month|min|ms|us|s|h|d|w|y)", value)
            seconds = sum(float(n) * units[u] for n, u in parts)
            if parts and seconds > time.clock_gettime(time.CLOCK_MONOTONIC):
                next_at = dt.datetime.fromtimestamp(time.time() + seconds - time.clock_gettime(time.CLOCK_MONOTONIC), dt.timezone.utc).isoformat()
        except (ValueError, AttributeError):
            pass
    return dict(enabled=observed, result=result, lastRunAt=started, nextRunAt=next_at)


def launchd(job, enabled):
    domain = "gui/" + str(os.getuid())
    label = job["unit"]
    target = domain + "/" + label
    plist = str(Path.home() / "Library/LaunchAgents" / (label + ".plist"))
    if not Path(plist).is_file():
        raise RuntimeError("job is not installed")
    import plistlib
    definition = plistlib.loads(Path(plist).read_bytes())
    if job.get("path"):
        folder = Path(job["path"])
        installed = json.loads((folder / "definition.json").read_text())
        args = definition.get("ProgramArguments", [])
        if len(args) != 2 or args[1] != installed["script"] or "# hive-jobs pause bridge" not in Path(args[1]).read_text():
            raise RuntimeError("launchd pause bridge is not installed")
        if enabled is not None:
            fd, name = tempfile.mkstemp(dir=folder, prefix=".enabled-")
            try:
                with os.fdopen(fd, "w") as stream:
                    json.dump(enabled, stream)
                os.replace(name, folder / "enabled.json")
            finally:
                if os.path.exists(name): os.unlink(name)
        try:
            on = json.loads((folder / "enabled.json").read_text()) is True
        except FileNotFoundError:
            on = True
        status = json.loads((folder / "status.json").read_text()) if (folder / "status.json").exists() else {}
        state = subprocess.run(["launchctl", "print", target], capture_output=True, text=True, timeout=8)
        if state.returncode:
            raise RuntimeError("launchd agent is not loaded")
        disabled = run(["launchctl", "print-disabled", domain])
        if re.search(r'"' + re.escape(label) + r'"\s*=>\s*true', disabled):
            raise RuntimeError("launchd agent is disabled outside Hive")
        result = status.get("result", "never")
        if result == "running" and "state = running" not in state.stdout:
            result = "unknown"
        return dict(enabled=on, result=result, lastRunAt=status.get("lastRunAt"), nextRunAt=None)
    if enabled is not None:
        raise RuntimeError("launchd job is view-only")
    disabled = run(["launchctl", "print-disabled", domain])
    match = re.search(r'"' + re.escape(label) + r'"\s*=>\s*(true|false)', disabled)
    on = not (match and match.group(1) == "true")
    probe = subprocess.run(["launchctl", "print", target], capture_output=True, text=True, timeout=8)
    text = probe.stdout
    code = re.search(r"last exit code = (\d+)", text)
    result = "running" if "state = running" in text else ("ok" if code and code.group(1) == "0" else "failed" if code else "unknown")
    return dict(enabled=bool(on) if probe.returncode == 0 or not on else None,
                result=result, lastRunAt=None, nextRunAt=None)


def cctv(job, enabled):
    root = Path(job["path"])
    folder = root / job["unit"]
    if enabled is not None:
        if not folder.is_dir():
            raise RuntimeError("CCTV job bridge is not installed")
        fd, name = tempfile.mkstemp(dir=folder, prefix=".enabled-")
        try:
            with os.fdopen(fd, "w") as stream:
                json.dump(enabled, stream)
            os.replace(name, folder / "enabled.json")
        finally:
            if os.path.exists(name):
                os.unlink(name)
    status = json.loads((folder / "status.json").read_text())
    if time.time() * 1000 - status["collectedAtMs"] > 90_000:
        raise RuntimeError("CCTV status is stale; schedule outcome is unknown")
    if enabled is not None:
        # The app reads the durable flag before every scheduled operation.
        # Wait for its heartbeat to confirm it observed the flag.
        for _ in range(60):
            status = json.loads((folder / "status.json").read_text())
            if status.get("enabled") == enabled:
                break
            time.sleep(0.2)
        else:
            raise RuntimeError("CCTV has not confirmed the change; refresh before retrying")
    return {key: status.get(key) for key in ("enabled", "result", "lastRunAt", "nextRunAt", "schedule")}


def main():
    request = json.loads(base64.b64decode(sys.argv[1]))
    job, enabled = request["job"], request.get("enabled")
    try:
        data = {"systemd": systemd, "launchd": launchd, "cctv": cctv}[job["kind"]](job, enabled)
        print(json.dumps({"ok": True, **data}))
    except Exception:
        # No remote output or config/secret paths cross the public API boundary.
        print(json.dumps({"ok": False, "error": "Host could not confirm job state. Refresh before retrying a change."}))


if __name__ == "__main__":
    main()
