"""Offline oneshot peer. Record the actual wire input and emit the selected response frames."""
import json
import os
from pathlib import Path
import sys

calls = Path("provider.jsonl")
index = len(calls.read_bytes().splitlines()) if calls.exists() else 0
record = {"ir": [json.loads(line) for line in sys.stdin.buffer],
          "model": os.environ["ANIX_MODEL"], "provider_bin": Path(__file__).name}
with calls.open("a") as sink:
    print(json.dumps(record), file=sink)
script = Path("responses.json")
frames = json.loads(script.read_text())[index] if script.exists() else [
    {"type": "text_delta", "text": "answer"},
    {"type": "usage", "input_tokens": 12, "output_tokens": 1},
    {"type": "done", "finish_reason": "stop"},
]
for frame in frames:
    print(json.dumps(frame))
