"""Exercise the documented self-check with a private runtime directory and offline endpoints."""
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import shutil
import socket
import stat
import subprocess
import threading

from offline_app import OfflineApp


class DoctorPeer(BaseHTTPRequestHandler):
    def reply(self):
        body = b'{"object":"list","data":[]}'
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    do_GET = do_HEAD = do_POST = reply

    def log_message(self, *_):
        pass


class Doctor(OfflineApp):
    def doctor(self):
        return subprocess.run([self.binary, "--doctor"], env=self.env, cwd=self.root, stdin=subprocess.DEVNULL,
                              capture_output=True, timeout=8)

    # RFC §2-02 — 默认 Provider 仅在用户 PATH 中可执行；实际启动必须找到它并交付回答。
    # RFC §R8-03 — 同一配置的自检先通过，移走该程序后失败并点名它；两次自检都不启动驱动。
    def test_doctor_resolves_a_custom_default_provider_from_path(self):
        driver_dir = self.root / "user-bin"
        driver_dir.mkdir()
        driver = (self.root / "first").rename(driver_dir / "record-provider")
        self.env["PATH"] = f"{driver_dir}:{self.env['PATH']}"
        self.config.write_text('[defaults]\nprovider="fixture"\nmodel="offline"\nshell="none"\n'
                               '[providers.fixture]\nbin="record-provider"\nmode="oneshot"\napi_key_env=""\n')
        installed = self.doctor()
        self.assertFalse(self.calls.exists())
        result = self.success("-q")
        # RFC-ASSERT §2-02
        self.assertEqual((result.stdout, [call["provider_bin"] for call in self.records(self.calls)]),
                         (b"answer", ["record-provider"]))
        driver.unlink()
        missing = self.doctor()
        # RFC-ASSERT §R8-03
        self.assertEqual((installed.returncode, missing.returncode, b"record-provider" in missing.stderr,
                          len(self.records(self.calls))), (0, 1, True, 1), (installed.stderr, missing.stderr))

    # RFC §3.1-06 — 使用独立 --doctor 入口，确认实际配置和可本地观测的检查成功。
    # RFC §R8-02 — 私有运行目录建立后保持 0700；管道和真实 flock 探测完成，探测文件已清理。
    def test_doctor_checks_valid_configuration_pipe_and_local_locking(self):
        result = self.doctor()
        runtime = Path(self.env["XDG_RUNTIME_DIR"]) / "anix"
        prefix = str(self.config).encode()
        # RFC-ASSERT §3.1-06
        self.assertEqual((result.returncode, prefix in result.stdout), (0, True), result.stderr)
        # RFC-ASSERT §R8-02
        self.assertEqual((b"/dev/fd" in result.stdout, b"flock" in result.stdout,
                          stat.S_IMODE(runtime.stat().st_mode), list(runtime.iterdir())),
                         (True, True, 0o700, []), result.stdout)

    # RFC §3.1-06 — 损坏的运行目录、默认 shell 或 Provider 权限分别使 --doctor 报错。
    # RFC §R8-03 — 依次破坏 shell 路径、Provider 权限和运行目录，分别定位失败对象；恢复后通过。
    def test_doctor_detects_bad_shell_insecure_driver_and_unusable_runtime_path(self):
        self.assertEqual(self.doctor().returncode, 0)
        original = self.config.read_text()
        missing = self.root / "missing-shell"
        self.config.write_text(original.replace('shell="none"', f"shell={json.dumps(str(missing))}"))
        bad_shell = self.doctor()
        self.config.write_text(original)
        driver = self.root / "first"
        driver.chmod(0o775)
        bad_driver = self.doctor()
        driver.chmod(0o700)
        broken_dir = self.root / "bad-runtime"
        broken_dir.mkdir()
        blocker = broken_dir / "anix"
        blocker.write_bytes(b"leave file intact")
        previous = self.env["XDG_RUNTIME_DIR"]
        self.env["XDG_RUNTIME_DIR"] = str(broken_dir)
        bad_runtime = self.doctor()
        self.env["XDG_RUNTIME_DIR"] = previous
        runtime_diagnostic = str(blocker).encode() in bad_runtime.stderr or b"flock" in bad_runtime.stderr
        # RFC-ASSERT §3.1-06, §R8-03
        self.assertEqual((all(r.returncode != 0 for r in (bad_shell, bad_driver, bad_runtime)),
                          str(missing).encode() in bad_shell.stderr,
                          b"StrictModes" in bad_driver.stderr and str(driver).encode() in bad_driver.stderr,
                          runtime_diagnostic, blocker.read_bytes(), self.doctor().returncode),
                         (True, True, True, True, b"leave file intact", 0))

    # RFC §3.1-06 — 在默认 Provider 设为本地参考驱动时，使用独立 --doctor 入口验收相同配置。
    # RFC §R8-04 — 同样的驱动和凭据，环回端点正常时检查通过，端口保留但未监听时必须反映检查失败。
    def test_doctor_reports_when_configured_loopback_provider_is_unreachable(self):
        binary = self.root / "anix-provider"
        shutil.copyfile(os.environ["ANIX_RFC_PROVIDER"], binary)
        binary.chmod(0o700)
        alias = self.root / "anix-provider-openai-compat"
        alias.symlink_to(binary.name)

        def configure(server):
            host, port = server
            self.config.write_text('[defaults]\nprovider="openai-compat"\nmodel="offline"\nshell="none"\n'
                                   f'[providers.openai-compat]\nbin={json.dumps(str(alias))}\n'
                                   f'base_url="http://{host}:{port}/v1"\napi_key_env=""\ntimeout_sec=2\n')

        with HTTPServer(("127.0.0.1", 0), DoctorPeer) as live:
            worker = threading.Thread(target=live.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True)
            worker.start()
            try:
                configure(live.server_address)
                healthy = self.doctor()
            finally:
                live.shutdown()
                worker.join(timeout=2)
        # RFC-ASSERT §3.1-06
        self.assertEqual((healthy.returncode, str(self.config).encode() in healthy.stdout), (0, True), healthy.stderr)
        with socket.socket() as reserved:
            # Holding the address avoids the port being reused by another service.
            reserved.bind(("127.0.0.1", 0))
            configure(reserved.getsockname())
            refused = self.doctor()
        # RFC-ASSERT §R8-04
        self.assertNotEqual(refused.returncode, 0, refused.stdout)

    # RFC §3.1-06 — 对无法作为运行目录的普通文件执行自检，确认命令仍给出失败。
    # RFC §R8-05 — 检查运行环境时遇到占用目录路径的普通文件，其内容和权限应保持原样。
    def test_doctor_leaves_regular_files_unchanged_when_runtime_directory_is_invalid(self):
        parent = Path(self.env["XDG_RUNTIME_DIR"])
        parent.mkdir()
        blocker = parent / "anix"
        blocker.write_bytes(b"independent file")
        blocker.chmod(0o640)
        result = self.doctor()
        # RFC-ASSERT §3.1-06
        self.assertNotEqual(result.returncode, 0, result.stdout)
        # RFC-ASSERT §R8-05
        self.assertEqual((blocker.read_bytes(), stat.S_IMODE(blocker.stat().st_mode)),
                         (b"independent file", 0o640), result.stderr)
