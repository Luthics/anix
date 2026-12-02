"""Independent Maildir writer invoked by the initial msh tool, before the input cycle commits."""
import os
from pathlib import Path

inbox = Path(os.environ["ANIX_INBOX"])
Path("peer-inbox").write_text(str(inbox))
draft = inbox / "tmp" / "100-20-1"
try:
    with draft.open("xb") as stream:
        stream.write(b"queued from tool")
        stream.flush()
        os.fsync(stream.fileno())
    draft.rename(inbox / "new" / draft.name)
except FileNotFoundError:
    Path("publish-result").write_text("missing directory")
    raise
Path("publish-result").write_text("published")
