"""Observable replacement shell. Record process wiring independently of the core implementation."""
import json
import os
from pathlib import Path
import stat
import sys

keys = ("ANIX_OUT", "ANIX_ERR", "ANIX_CTL", "ANIX_CONFIG", "ANIX_MODEL", "ANIX_INBOX",
        "ANIX_TRACE_FD", "ANIX_LOG", "ANIX_TRACE_LEVEL", "ANIX_TOOL_ARGS", "ANIX_TEST_PARENT_ONLY",
        "ANIX_EXEC_TIMEOUT_SEC", "ANIX_EXEC_KILL_ON_TIMEOUT", "PEER_MARKER", "OPENAI_API_KEY")
env = {key: os.environ[key] for key in keys if key in os.environ}
channels = {key: stat.S_ISFIFO(os.stat(env[key]).st_mode)
            for key in ("ANIX_OUT", "ANIX_ERR", "ANIX_CTL") if key in env}
stdin = os.fstat(0)
Path("shell-observation").write_text(json.dumps({
    "args": sys.argv[1:], "cwd": os.getcwd(), "pgrp": os.getpgrp(), "pid": os.getpid(),
    "stdin_devnull": stat.S_ISCHR(stdin.st_mode) and stdin.st_rdev == os.stat(os.devnull).st_rdev,
    "env": env, "channels": channels, "path": os.environ["PATH"].split(os.pathsep),
}))
# Open independently for each write, as shell > redirections would do.
if "ANIX_OUT" in env:
    for chunk in (b"one\x00", b"two\xff"):
        with open(env["ANIX_OUT"], "wb", buffering=0) as out:
            out.write(chunk)
with open(env["ANIX_ERR"], "wb", buffering=0) as err:
    err.write(b"PEER-DIAGNOSTIC\n")
os.write(1, b"TOOL-STDOUT\n")
os.write(2, b"TOOL-STDERR\n")
sys.exit(124)
