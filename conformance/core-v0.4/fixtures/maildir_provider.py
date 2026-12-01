"""Capture receiver state before emitting the offline response."""
import json
import socket
from pathlib import Path
import sys

request = [json.loads(line) for line in sys.stdin.buffer]
wal = Path("tree.wal")
capture = {
    "request": request,
    "wal": [json.loads(line) for line in wal.read_bytes().splitlines()] if wal.exists() else [],
    "queues": {name: sorted(p.name for p in Path("inbox", name).iterdir())
               for name in ("new", "cur", "done") if Path("inbox", name).is_dir()},
    "replies": sorted(str(p) for p in Path(".").glob("peer-*/new/*")),
}
with Path("calls.jsonl").open("a") as log:
    print(json.dumps(capture), file=log)
# A crash test can stop the receiver at a precise protocol boundary: the
# complete input is visible in the capture and no response frame exists yet.
if Path("provider-barrier.sock").exists():
    with socket.socket(socket.AF_UNIX) as barrier:
        barrier.settimeout(8)
        barrier.connect("provider-barrier.sock")
        barrier.sendall(b"R")
        if barrier.recv(1) != b"G":
            sys.exit(0)
print(json.dumps({"type": "text_delta", "text": Path("answer").read_text()}))
print(json.dumps({"type": "done", "finish_reason": "stop"}))
