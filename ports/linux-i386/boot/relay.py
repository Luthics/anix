#!/usr/bin/env python3
"""Relay canonical Anix Provider JSONL between COM1 and the stock Provider."""

import argparse
import json
import os
from pathlib import Path
import select
import socket
import subprocess
import time
import tty
from contextlib import contextmanager


class Serial:
    def __init__(self, fd):
        self.fd = fd
        self.buffer = bytearray()

    def send(self, data):
        pending = memoryview(data)
        while pending:
            if not select.select([], [self.fd], [], 30)[1]:
                raise TimeoutError('COM1 write expired')
            try:
                pending = pending[os.write(self.fd, pending):]
            except BlockingIOError:
                continue

    def line(self, timeout):
        deadline = time.monotonic() + timeout
        while True:
            end = self.buffer.find(b'\n')
            if end != -1:
                line = bytes(self.buffer[:end]).rstrip(b'\r')
                del self.buffer[: end + 1]
                return line
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([self.fd], [], [], remaining)[0]:
                raise TimeoutError('COM1 read expired')
            chunk = os.read(self.fd, 4096)
            if not chunk:
                raise EOFError('COM1 closed')
            self.buffer.extend(chunk)
            if len(self.buffer) > 1024 * 1024:
                raise ValueError('COM1 frame too large')


@contextmanager
def serial_fd(port):
    if Path(port).is_socket():
        with socket.socket(socket.AF_UNIX) as channel:
            channel.connect(port)
            channel.setblocking(False)
            yield channel.fileno()
        return
    fd = os.open(port, os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
    try:
        tty.setraw(fd)
        yield fd
    finally:
        os.close(fd)


def relay(port, provider, output, hello, session, startup_timeout):
    output.mkdir(parents=True, exist_ok=False)
    with serial_fd(port) as fd:
        serial = Serial(fd)
        deadline = time.monotonic() + startup_timeout
        next_probe = 0
        with (output / 'startup.log').open('wb') as startup:
            while (now := time.monotonic()) < deadline:
                if now >= next_probe:
                    serial.send(b'ANIX START\n')
                    next_probe = now + 1
                try:
                    line = serial.line(min(deadline, next_probe) - now)
                except TimeoutError:
                    continue
                startup.write(line + b'\n')
                startup.flush()
                if line.lstrip(b'\r') == hello:
                    break
            else:
                raise TimeoutError('The guest did not start the Rust runtime')
        if session is not None:
            serial.send(b'ANIX SESSION ' + session + b'\n')

        with (output / 'provider.stderr').open('wb') as error_log, \
             (output / 'requests.jsonl').open('wb') as requests, \
             (output / 'provider.jsonl').open('wb') as responses, \
             (output / 'guest.wal').open('wb') as wal:
            env = dict(os.environ, ANIX_PROVIDER_MODE='coprocess')
            with subprocess.Popen([provider, 'openai-compat'], stdin=subprocess.PIPE,
                                  stdout=subprocess.PIPE, stderr=error_log, env=env) as process:
                try:
                    while True:
                        line = serial.line(90)
                        if line.startswith(b'ANIX WAL '):
                            wal.write(line.removeprefix(b'ANIX WAL ') + b'\n')
                            wal.flush()
                            continue
                        if line.startswith(b'ANIX MSG '):
                            with (output / 'replies.jsonl').open('ab') as replies:
                                replies.write(line.removeprefix(b'ANIX MSG ') + b'\n')
                            continue
                        if line == b'ANIX COMPLETE':
                            print('The guest returned its Rust WAL')
                            return
                        if line.startswith(b'ANIX ERROR '):
                            raise RuntimeError(line.decode('utf-8', errors='replace'))
                        request = json.loads(line)
                        if request.get('type') != 'request':
                            raise ValueError('Expected a canonical Provider request')
                        requests.write(line + b'\n')
                        requests.flush()
                        process.stdin.write(line + b'\n')
                        process.stdin.flush()
                        for frame in process.stdout:
                            responses.write(frame)
                            responses.flush()
                            serial.send(frame)
                            if json.loads(frame).get('type') in ('done', 'error'):
                                break
                        else:
                            raise EOFError('Provider closed before a terminal event')
                finally:
                    process.stdin.close()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('port')
    parser.add_argument('provider')
    parser.add_argument('output', type=Path)
    parser.add_argument('guest', nargs='?', default='rust-tiny 0.01')
    parser.add_argument('--session', type=Path, help='Send the device session manifest after startup')
    parser.add_argument('--startup-timeout', type=int, default=120, help='Seconds to wait for the guest handshake')
    args = parser.parse_args()
    if args.startup_timeout < 1:
        parser.error('startup timeout must be positive')
    session_json = None
    if args.session is not None:
        session_json = json.dumps(json.loads(args.session.read_text(encoding='utf-8'))).encode()
        if len(b'ANIX SESSION ') + len(session_json) > 8192:
            parser.error('the encoded session exceeds the device UART line limit')
    relay(args.port, args.provider, args.output, f'ANIX HELLO {args.guest}'.encode(), session_json, args.startup_timeout)
