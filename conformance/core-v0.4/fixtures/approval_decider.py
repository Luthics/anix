"""Return a real verdict while a short-lived helper retains a selected pipe."""
import os
from pathlib import Path
import subprocess
import sys
import time


release = Path(os.environ["FIXTURE_RELEASE"])
if len(sys.argv) > 1 and sys.argv[1] == "hold-pipe":
    deadline = time.monotonic() + 15
    while not release.exists() and time.monotonic() < deadline:
        time.sleep(0.02)
    sys.exit(0)

sys.stdin.buffer.read()
stream = os.environ["FIXTURE_STREAM"]
subprocess.Popen([sys.executable, __file__, "hold-pipe"], stdin=subprocess.DEVNULL,
                 stdout=None if stream == "stdout" else subprocess.DEVNULL,
                 stderr=None if stream == "stderr" else subprocess.DEVNULL)
print("fixture policy refused", flush=True)
marker = Path(os.environ["FIXTURE_PID"])
staged = marker.with_suffix(".staged")
staged.write_text(str(os.getpid()))
staged.replace(marker)
sys.exit(int(os.environ["FIXTURE_VERDICT"]))
