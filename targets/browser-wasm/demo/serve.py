#!/usr/bin/env python3
"""Loopback test server for the browser platform and the existing Provider adapter."""

import argparse
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess


class Handler(SimpleHTTPRequestHandler):
    def __init__(self, *args, directory, provider, **kwargs):
        self.provider = provider
        super().__init__(*args, directory=directory, **kwargs)

    def do_POST(self):
        if self.path != '/provider':
            self.send_error(404)
            return
        try:
            length = int(self.headers['Content-Length'])
            if not 0 < length <= 4 * 1024 * 1024:
                raise ValueError('Invalid request size')
            body = self.rfile.read(length)
            request = json.loads(body)
            if not isinstance(request, dict) or request.get('type') != 'request':
                raise ValueError('Expected a canonical Anix Provider request')
        except (KeyError, TypeError, ValueError):
            self.send_error(400)
            return

        try:
            result = subprocess.run(
                [self.provider, 'openai-compat'], input=body + b'\n', capture_output=True,
                env=dict(os.environ, ANIX_PROVIDER_MODE='coprocess'), timeout=100, check=True,
            )
        except subprocess.TimeoutExpired:
            self.send_error(504)
            return
        except (OSError, subprocess.CalledProcessError):
            self.send_error(502)
            return
        self.send_response(200)
        self.send_header('Content-Type', 'application/jsonl; charset=utf-8')
        self.send_header('Content-Length', str(len(result.stdout)))
        self.end_headers()
        self.wfile.write(result.stdout)


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('directory', type=Path)
    parser.add_argument('provider', type=Path)
    parser.add_argument('--port', type=int, default=8780)
    args = parser.parse_args()
    handler = partial(Handler, directory=str(args.directory.resolve()), provider=str(args.provider.resolve()))
    ThreadingHTTPServer(('127.0.0.1', args.port), handler).serve_forever()
