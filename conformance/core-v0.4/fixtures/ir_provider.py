"""Offline wire peer accepting either one JSONL IR or a series of single-line coprocess requests."""
import json
import os
from pathlib import Path
import sys


def requests():
    if os.environ["ANIX_PROVIDER_MODE"] == "oneshot":
        yield [json.loads(line) for line in sys.stdin.buffer], None
    else:
        for line in sys.stdin.buffer:
            wire = json.loads(line)
            yield [wire["header"], *wire["messages"]], wire


calls = Path("provider.jsonl")
index = len(calls.read_bytes().splitlines()) if calls.exists() else 0
script = Path("responses.json")
for ir, wire in requests():
    record = {"ir": ir, "model": os.environ["ANIX_MODEL"], "provider_bin": Path(__file__).name,
              "pid": os.getpid(), "wire": wire,
              "env": {key: os.environ.get(key) for key in ("ANIX_SESSION_ID", "ANIX_MODEL", "ANIX_PROVIDER_MODE",
                                                           "ANIX_PROVIDER_BASE_URL", "ANIX_PROVIDER_API_KEY",
                                                           "ANIX_PROVIDER_TIMEOUT_SEC")}}
    with calls.open("a") as sink:
        print(json.dumps(record), file=sink)
    frames = json.loads(script.read_text())[index] if script.exists() else [
        {"type": "text_delta", "text": "answer"},
        {"type": "usage", "input_tokens": 12, "output_tokens": 1},
        {"type": "done", "finish_reason": "stop"},
    ]
    for frame in frames:
        print(json.dumps(frame), flush=True)
    index += 1
