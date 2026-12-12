"""Small helpers shared by the bots."""
from __future__ import annotations

import json
import os
from contextlib import contextmanager
from datetime import datetime
from zoneinfo import ZoneInfo

from src.config import path

DONE, STOPPED, NOT_YET = 0, 2, 3


def now_nl(s: dict) -> datetime:
    return datetime.now(ZoneInfo(s["bot"]["timezone"]))


def pid_alive(pid: int | None) -> bool:
    """Is this process still running? (Windows: tasklist; never raises.)"""
    if not pid:
        return False
    import subprocess
    try:
        out = subprocess.run(["tasklist", "/FI", f"PID eq {pid}", "/NH"], capture_output=True, text=True, timeout=10,
                             creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0)).stdout
        return str(pid) in out
    except Exception:  # noqa: BLE001
        return False


def spawn_detached(args: list[str], cwd, out) -> "subprocess.Popen":
    """Start a long job that must outlive this process. Windows Task Scheduler puts everything a task starts in
    one job object and kills it when the task (one scheduler tick, ~20 s) ends, so the job asks to break away
    from it. If the job object forbids that, it starts normally (it then only survives manual runs)."""
    import subprocess
    base = (getattr(subprocess, "DETACHED_PROCESS", 0) | getattr(subprocess, "CREATE_NO_WINDOW", 0)
            | getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0))
    breakaway = getattr(subprocess, "CREATE_BREAKAWAY_FROM_JOB", 0x01000000)
    try:
        return subprocess.Popen(args, cwd=cwd, stdout=out, stderr=subprocess.STDOUT, creationflags=base | breakaway)
    except OSError:
        return subprocess.Popen(args, cwd=cwd, stdout=out, stderr=subprocess.STDOUT, creationflags=base)


def summary(text: str) -> None:
    """The one line the scheduler shows for this run (dashboard 'Bots' panel)."""
    print(f"SUMMARY: {text}", flush=True)


def bots_dir():
    d = path("logs", "bots")
    d.mkdir(parents=True, exist_ok=True)
    return d


def write_json(file, data) -> None:
    tmp = file.with_suffix(".tmp")
    tmp.write_text(json.dumps(data, indent=1, default=str), encoding="utf-8")
    os.replace(tmp, file)


def read_json(file, default=None):
    try:
        return json.loads(file.read_text(encoding="utf-8"))
    except (FileNotFoundError, json.JSONDecodeError):
        return default


@contextmanager
def bot_lock(name: str, max_age_s: int = 3600):
    """One copy of a bot at a time (a second start exits quietly). A lock older than max_age_s is from a crash."""
    f = bots_dir() / f"{name}.lock"
    try:
        fd = os.open(f, os.O_CREAT | os.O_EXCL | os.O_WRONLY)
    except FileExistsError:
        if datetime.now().timestamp() - f.stat().st_mtime < max_age_s:
            raise SystemExit(f"{name} is already running ({f.name}).")
        f.unlink()
        fd = os.open(f, os.O_CREAT | os.O_EXCL | os.O_WRONLY)
    os.write(fd, str(os.getpid()).encode())
    try:
        yield
    finally:
        os.close(fd)
        f.unlink(missing_ok=True)
