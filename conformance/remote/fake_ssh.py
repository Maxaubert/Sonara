"""Stands in for ssh: runs the relay file of the home given, as the other
computer would. While a file ``down`` is next to that home there is no
network: a running link is cut and a new one fails."""
import os
import subprocess
import sys
import time
from pathlib import Path

home = Path(sys.argv[1])
down = home.parent / "down"
if down.exists():
    sys.exit("far: Connection timed out")
windows = sys.platform == "win32"
cmd = ["cmd", "/c", str(home / "relay.cmd")] if windows else ["/bin/sh", str(home / "relay.sh")]
relay = subprocess.Popen(cmd, env={**os.environ, "SONARA_HOME": str(home)})
while relay.poll() is None:
    if down.exists():
        if windows:  # the shell and the relay it started
            subprocess.run(["taskkill", "/T", "/F", "/PID", str(relay.pid)], capture_output=True)
        else:
            relay.kill()
        sys.exit("far: Connection reset")
    time.sleep(0.05)
sys.exit(relay.returncode)
