"""Disposable controlling terminals for CLI conformance checks."""
from contextlib import contextmanager
import fcntl
import os
import pty
import select
import subprocess
import termios
import time


@contextmanager
def controlling_terminal(argv, cwd, env):
    """Start a process on its own controlling terminal and yield its PTY and handle."""
    master, slave = pty.openpty()

    def acquire_terminal():
        os.setsid()
        fcntl.ioctl(0, termios.TIOCSCTTY, 0)

    try:
        process = subprocess.Popen(argv, cwd=cwd, env=env, stdin=slave, stdout=slave,
                                   stderr=slave, preexec_fn=acquire_terminal)
        try:
            yield master, process
        finally:
            # Closing the master also releases a shell exiting on Darwin.
            os.close(master)
            master = -1
            try:
                process.wait(timeout=2)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=2)
    finally:
        os.close(slave)
        if master >= 0:
            os.close(master)


def read_until_any(master, markers):
    seen = bytearray()
    deadline = time.monotonic() + 8
    while True:
        for marker in markers:
            if marker in seen:
                return marker, bytes(seen)
        timeout = deadline - time.monotonic()
        if timeout <= 0 or not select.select([master], [], [], timeout)[0]:
            raise AssertionError(f"timed out waiting for {markers!r}: {bytes(seen)!r}")
        chunk = os.read(master, 8192)
        if not chunk:
            raise AssertionError(f"terminal closed before {markers!r}: {bytes(seen)!r}")
        seen.extend(chunk)


def read_until(master, marker):
    return read_until_any(master, (marker,))[1]


def interrupt_after_provider_stdout_eof(root, bin_dir, example):
    """Interrupt the foreground example after its oneshot Provider closes stdout but before it exits."""
    (root / "bash.agent").symlink_to(example)
    config = root / ".config/anix"
    config.mkdir(parents=True)
    (config / "config.toml").write_text("[providers.openai-responses]\nbin='local-provider'\nmode='oneshot'\n")
    provider = root / "local-provider"
    provider.write_text("""#!/bin/sh
/bin/cat > request
trap 'printf term > stopped; exit 0' TERM
printf '%s\\n' '{"type":"text_delta","text":"fixture-final"}' '{"type":"done","finish_reason":"stop"}'
exec 1>&-
/bin/sleep 0.25
printf ready > stdout-closed
/bin/sleep 5
printf finished > natural-exit
""")
    provider.chmod(0o700)
    prompt = b"RFC-ready> "
    env = {"HOME": str(root), "PATH": f"{root}:{bin_dir}:/usr/bin:/bin",
           "TERM": "dumb", "RFC_PROMPT": prompt.decode(), "XDG_RUNTIME_DIR": str(root / "run")}
    with controlling_terminal(["/bin/bash", "--noprofile", "--norc", "-i"], root, env) as (master, _):
        os.write(master, b"PS1=$RFC_PROMPT\n")
        read_until(master, prompt)
        os.write(master, b'./bash.agent --trace-fd=7 "xxx" 7>trace\n')
        # Interrupt during child cleanup regardless of how anix formats
        # the final delta. Allow its pipe reader time to observe EOF.
        deadline = time.monotonic() + 4
        while not (root / "stdout-closed").exists():
            if time.monotonic() >= deadline:
                raise AssertionError("provider did not close stdout")
            time.sleep(.01)
        os.write(master, b"\x03")
        output = read_until(master, prompt)
        os.write(master, b'printf "%s" "$?" | cat > result\n')
        read_until(master, prompt)
        os.write(master, b"exit\n")
    return output
