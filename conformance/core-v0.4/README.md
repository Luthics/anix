# Core v0.4 黑盒验收

在测试分支运行以下命令，参数指向待验收的 Anix 应用检出目录。脚本从该目录读取 `docs/RFC.md`，使用其锁定依赖构建二进制，并输出实际 Git SHA、RFC 版本和条款行号。

```sh
python3 -B conformance/core-v0.4/check.py /path/to/anix
```

每项用例在源码中标注 RFC 编号和预期结果。[条款清单](tests/rfc-requirements.tsv) 反向记录原文锚点、具体行为及测试名。检查器逐项核对两个方向，运行用例并检查标记的断言是否执行。Tree WAL 用例在私有临时目录中运行本地 Mock Provider。`aclr` 的命令行为来自应用检出目录的 `docs/RUNTIME.md` §5，其输出帧按 Core RFC §6.2 检查。

`Current Core conformance` 在一次 CI 运行开始时解析 `main` 的 SHA，Linux 与 macOS 使用同一次提交。测试分支根目录的旧版 CI 和索引仍用于追溯 [v1.2.0-rfc 基线](https://github.com/Luthics/anix/tree/83522992ad7b99bea8738c46e94afe0347a0e64b/tests)。当前清单仅统计已经迁移或新增的用例。
