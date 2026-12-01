"""Run the reference installers offline, then launch the actual installed binaries."""
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import unittest


PRIVATE = Path("libexec/anix")
LAYOUT = {"anix": Path("bin"), "msh": PRIVATE, "anix-approve": PRIVATE, "anix-provider": PRIVATE,
          "anix-hook": PRIVATE, "aview": PRIVATE / "tools", "aclr": PRIVATE / "tools",
          "aplan": PRIVATE / "tools", "asub": PRIVATE / "tools"}
DIALECTS = ("openai-responses", "openai-compat", "anthropic")
HOOKS = ("10-agents-md", "15-memory", "20-skills", "30-tips")
PORTABLE_TOOLS = ("aview", "aclr", "aplan")


def mode(path):
    return stat.S_IMODE(path.stat().st_mode)


class Installation(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.app = Path(os.environ["ANIX_RFC_APPLICATION"])
        build = Path(os.environ["ANIX_RFC_BUILD_DIR"])
        temp = tempfile.TemporaryDirectory(prefix="anix-assets-")
        cls.addClassCleanup(temp.cleanup)
        cls.assets = Path(temp.name)
        cls.version = "v0.0.0-rfc-fixture"
        arch = {"arm64": "aarch64", "amd64": "x86_64"}.get(platform.machine(), platform.machine())
        system = {"Linux": "unknown-linux-musl", "Darwin": "apple-darwin"}[platform.system()]
        stage = f"anix-{cls.version}-{arch}-{system}"
        archive = cls.assets / (stage + ".tar.gz")
        with tarfile.open(archive, "w:gz", compresslevel=1) as tar:
            for name, directory in LAYOUT.items():
                tar.add(build / name, arcname=f"{stage}/{directory}/{name}")
            for dialect in DIALECTS:
                link = tarfile.TarInfo(f"{stage}/{PRIVATE}/anix-provider-{dialect}")
                link.type = tarfile.SYMTYPE
                link.linkname = "anix-provider"
                tar.addfile(link)
            tar.add(cls.app / "examples/bash.agent", arcname=f"{stage}/examples/bash.agent")
        with archive.open("rb") as stream:
            checksum = hashlib.file_digest(stream, "sha256").hexdigest()
        (cls.assets / "SHA256SUMS.txt").write_text(f"{checksum}  {archive.name}\n")
        # The real installer only gets an archive and its checksum. Even an
        # unexpected fallback is routed to a local peer that cannot use HTTP.
        curl = cls.assets / "curl"
        curl.write_text(f"""#!/bin/sh
set -eu
while [ "$#" -gt 0 ]; do
    case "$1" in
        -o) dest=$2; shift 2 ;;
        https://*) url=$1; shift ;;
        *) shift ;;
    esac
done
case "$url" in
    "https://github.com/Luthics/anix/releases/download/{cls.version}/{archive.name}"|\
"https://github.com/Luthics/anix/releases/download/{cls.version}/SHA256SUMS.txt")
        exec /bin/cp "$FIXTURE_ASSETS/${{url##*/}}" "$dest" ;;
    *) exit 1 ;;
esac
""")
        curl.chmod(0o700)
        for name in ("gh", "wget"):
            tool = cls.assets / name
            tool.write_text("#!/bin/sh\nexit 1\n")
            tool.chmod(0o700)

    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="anix-install-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()

    def environment(self, home):
        return {"HOME": str(home), "XDG_RUNTIME_DIR": str(home / "run"),
                "PATH": f"{home}/.local/bin:/usr/bin:/bin"}

    def source_install(self, home, env):
        cargo = shutil.which("cargo")
        self.assertIsNotNone(cargo)
        build_env = {**env, "PATH": f"{Path(cargo).parent}:{env['PATH']}", "CARGO_NET_OFFLINE": "true"}
        for key, directory in (("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")):
            build_env[key] = os.environ.get(key, str(Path.home() / directory))
        if "RUSTUP_TOOLCHAIN" in os.environ:
            build_env["RUSTUP_TOOLCHAIN"] = os.environ["RUSTUP_TOOLCHAIN"]
        return subprocess.run(["/bin/bash", self.app / "scripts/install-local.sh"], cwd=home, env=build_env,
                              stdin=subprocess.DEVNULL, capture_output=True, timeout=180)

    def release_install(self, home, env):
        release_env = {**env, "PATH": f"{self.assets}:{env['PATH']}", "FIXTURE_ASSETS": str(self.assets),
                       "ANIX_VERSION": self.version, "TMPDIR": str(home)}
        with (self.app / "install.sh").open("rb") as installer:
            return subprocess.run(["/bin/sh"], cwd=home, env=release_env, stdin=installer,
                                  capture_output=True, timeout=40)

    def install(self, entry, home, env):
        result = entry(home, env)
        self.assertEqual(result.returncode, 0, result.stderr)

    def anix(self, home, env, *args, stdin=b""):
        return subprocess.run(["anix", *args], cwd=home, env=env, input=stdin, capture_output=True, timeout=8)

    # RFC §3.1-05 — 安装后从用户 PATH 调用 anix --version；版本应与应用 checkout 构建的真实二进制相同。
    # RFC §2-04 — 用户 PATH 仅发现公开入口；私有组件按 FHS 目录布局安装。
    # RFC §1.3-03 — 真实参考发行包分别安装独立 msh、审批器、Provider 软链、工具和外部钩子。
    # RFC §R2-01 — 用户 bin 只增加 anix 并保留既有文件，执行 --version 使用该入口。
    # RFC §R2-02 — msh 可执行文件位于私有 libexec。
    # RFC §R2-03 — anix-approve 可执行包装器位于同一私有目录。
    # RFC §R2-04 — 三个异名软链均指向同一个真实 Provider 二进制。
    # RFC §R2-05 — aview、aclr、aplan 位于 Core 注入的私有工具目录。
    # RFC §R2-06 — 20-skills 和 30-tips 的安装链接解析为可执行、不可由 group/world 写入的独立钩子。
    # RFC §R7-10 — 安装脚本发布全部四个前置钩子，实际执行目标权限为 0755。
    # RFC §R8-01 — 两个安装入口都从私有 HOME 启动实际二进制，且安装默认 skills/tips 钩子。
    def test_source_and_release_installers_publish_the_fhs_layout(self):
        expected_version = subprocess.check_output([os.environ["ANIX_RFC_BINARY"], "--version"], timeout=8)
        for entry in (self.source_install, self.release_install):
            with self.subTest(entry=entry.__name__):
                home = self.root / entry.__name__
                prefix = home / ".local"
                (prefix / "bin").mkdir(parents=True)
                existing = prefix / "bin/retained"
                existing.write_bytes(b"existing")
                env = self.environment(home)
                self.install(entry, home, env)
                version = self.anix(home, env, "--version")
                # RFC-ASSERT §3.1-05, §R2-01, §R8-01
                self.assertEqual((version.returncode, version.stdout, os.access(prefix / "bin/anix", os.X_OK),
                                  {path.name for path in existing.parent.iterdir()}, existing.read_bytes()),
                                 (0, expected_version, True, {"anix", "retained"}, b"existing"))
                private = prefix / PRIVATE
                # RFC-ASSERT §2-04, §R2-02, §R2-03
                self.assertTrue(all(os.access(private / component, os.X_OK) for component in ("msh", "anix-approve")))
                provider = private / "anix-provider"
                aliases = [private / f"anix-provider-{dialect}" for dialect in DIALECTS]
                # RFC-ASSERT §R2-04, §1.3-03
                self.assertEqual((os.access(provider, os.X_OK),
                                  [path.is_symlink() and path.samefile(provider) for path in aliases]),
                                 (True, [True] * len(DIALECTS)))
                # RFC-ASSERT §R2-05, §1.3-03
                self.assertTrue(all(os.access(private / "tools" / name, os.X_OK) for name in PORTABLE_TOOLS))
                directory = home / ".config/anix/hooks/pre-context.d"
                # RFC-ASSERT §R2-06, §R8-01
                self.assertEqual([mode(directory / name) & 0o722 for name in ("20-skills", "30-tips")], [0o700] * 2)
                # RFC-ASSERT §R7-10
                self.assertEqual({name: mode(directory / name) for name in HOOKS}, dict.fromkeys(HOOKS, 0o755))

    # RFC §3.1-05 — 两种入口安装后都先执行实际 anix --version，验证本地可调用。
    # RFC §R8-01 — 从空配置目录安装后，读取初始 TOML 模板，检查默认模型及 Provider 的关联项。
    def test_both_installers_supply_a_parseable_initial_config(self):
        for entry in (self.release_install, self.source_install):
            with self.subTest(entry=entry.__name__):
                home = self.root / entry.__name__
                home.mkdir()
                env = self.environment(home)
                env["XDG_CONFIG_HOME"] = str(home / "config")
                self.install(entry, home, env)
                version = self.anix(home, env, "--version")
                # RFC-ASSERT §3.1-05
                self.assertEqual((version.returncode, version.stdout.startswith(b"anix ")), (0, True), version.stderr)
                config = home / "config/anix/config.toml"
                # RFC-ASSERT §R8-01
                self.assertTrue(config.is_file(), f"{entry.__name__} did not create {config}")
                content = tomllib.loads(config.read_text())
                name = content["defaults"]["provider"]
                # RFC-ASSERT §R8-01
                self.assertEqual((name in content["providers"], bool(content["defaults"]["model"])), (True, True))

    # RFC §2-01 — 用已安装的 anix-approve -- msh 启动真实工具，模型请求中回读 command -v aclr 的私有路径。
    # RFC §8.3-01 — FHS 链接安装的 20-skills 与 30-tips 修改 Provider 实际收到的 system IR。
    # RFC §R7-01 — 对验证中确实会运行的两个已安装钩子分别创建空掩码及 /dev/null 软链，重装后仍生效。
    # RFC §R4-01 — 由参考包装器的 --mode auto 放行，并由 FHS 内的 msh 执行实际命令。
    def test_installed_runtime_dispatches_wrapped_shell_and_preserves_hook_masks(self):
        env = self.environment(self.root)
        self.install(self.release_install, self.root, env)
        config_home = self.root / ".config/anix"
        hook_dir = config_home / "hooks/pre-context.d"
        skill = self.root / ".anix/skills/offline-fixture/SKILL.md"
        skill.parent.mkdir(parents=True)
        skill.write_text("---\nname: offline-fixture\ndescription: uniquely installed skill\n---\nFixture text.\n")
        fixture = Path(__file__).resolve().parents[1] / "fixtures/ir_provider.py"
        provider = self.root / "offline-driver"
        provider.write_text(f"#!{sys.executable}\n" + fixture.read_text())
        provider.chmod(0o700)
        config = config_home / "config.toml"
        original = (f'[defaults]\nprovider="fixture"\nmodel="installed-model"\n'
                    'shell="anix-approve --mode auto -- msh"\n'
                    f'[providers.fixture]\nbin={json.dumps(str(provider))}\nmode="oneshot"\n')
        config.write_text(original)
        case = self.root / "offline.agent"
        case.write_text("Offline distribution fixture.")
        command = {"type": "tool_call", "name": "shell", "id": "inventory",
                   "arguments": {"cmd": "command -v aclr; printf installed-shell"}}
        frames = [[command, {"type": "done", "finish_reason": "tool_calls"}],
                  [{"type": "text_delta", "text": "installed reply"}, {"type": "done", "finish_reason": "stop"}]]
        (self.root / "responses.json").write_text(json.dumps(frames))
        observations = self.root / "provider.jsonl"
        for masked in (False, True):
            with self.subTest(masked=masked):
                if masked:
                    for name in ("20-skills", "30-tips"):
                        (hook_dir / name).unlink()
                    (hook_dir / "20-skills").touch()
                    (hook_dir / "30-tips").symlink_to("/dev/null")
                    self.install(self.release_install, self.root, env)
                    observations.unlink()
                result = self.anix(self.root, env, "-q", case, "--", "offline input")
                self.assertEqual(result.returncode, 0, result.stderr)
                before, after = [json.loads(line)["ir"] for line in observations.read_bytes().splitlines()]
                system = "\n".join(row["text"] for row in before if row.get("role") == "system")
                tool, = [row["text"] for row in after if row.get("role") == "tool"]
                aclr = self.root / ".local" / PRIVATE / "tools/aclr"
                # RFC-ASSERT §2-01, §R4-01
                self.assertEqual((str(aclr) in tool, "installed-shell" in tool, result.stdout),
                                 (True, True, b"installed reply"))
                # RFC-ASSERT §8.3-01, §R7-01
                self.assertEqual(("uniquely installed skill" in system, "<runtime_tips>" in system, config.read_text()),
                                 (not masked, not masked, original))
