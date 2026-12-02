"""Check the current release ELF artifacts on their target architecture."""
import os
from pathlib import Path
import re
import subprocess
import unittest


RELEASE_PROGRAMS = (
    "anix", "msh", "anix-approve", "anix-hook", "anix-provider", "aview", "aclr", "aplan", "asub", "aedit",
)
ELF_MACHINES = {"x86_64": "Advanced Micro Devices X86-64", "aarch64": "AArch64"}


class MuslRelease(unittest.TestCase):
    # RFC §R8-08 — 两种原生架构的当前发行 ELF 均无解释器和 DT_NEEDED，且带可加载程序段。
    # RFC §3.1-11 — 在目标 Linux 内核直接启动同一静态 Core 的公开 --version 入口。
    # RFC §1.4-02 — 静态 Core 列出的线协议版本为 1，能同有执行权限的发行产物对应。
    def test_native_musl_release_builds_and_loads_the_shipped_programs(self):
        target = os.environ["ANIX_RFC_MUSL_TARGET"]
        directory = Path(os.environ["ANIX_RFC_BUILD_DIR"])
        architecture = target.split("-")[0]
        self.assertEqual(os.uname().machine, architecture)
        env = {**os.environ, "LC_ALL": "C"}
        for name in RELEASE_PROGRAMS:
            with self.subTest(program=name, target=target):
                path = directory / name
                read = subprocess.run(["readelf", "-W", "-h", "-l", "-d", path],
                                      env=env, capture_output=True, text=True, timeout=8)
                header = read.stdout
                machine = re.search(r"^\s*Machine:\s+(.+)$", header, re.M)
                # RFC-ASSERT §R8-08
                self.assertEqual((read.returncode, read.stderr, os.access(path, os.X_OK),
                                  machine[1] if machine else None, bool(re.search(r"^\s*Class:\s+ELF64$", header, re.M)),
                                  bool(re.search(r"^\s*Type:\s+(?:EXEC|DYN)\b", header, re.M)),
                                  bool(re.search(r"^\s*LOAD\s", header, re.M)),
                                  bool(re.search(r"^\s*INTERP\s", header, re.M)), "(NEEDED)" in header),
                                 (0, "", True, ELF_MACHINES[architecture], True, True, True, False, False), read.stderr)
        version = subprocess.run([directory / "anix", "--version"], env=env, capture_output=True, text=True, timeout=8)
        # RFC-ASSERT §3.1-11
        self.assertEqual((version.returncode, version.stderr, version.stdout.startswith("anix ")), (0, "", True))
        # RFC-ASSERT §1.4-02
        self.assertRegex(version.stdout, r"\(ir_version=1\)\n$")
