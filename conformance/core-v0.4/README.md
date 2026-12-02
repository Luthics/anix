# Core v0.4 黑盒验收

在测试分支运行以下命令，参数指向待验收的 Anix 应用检出目录。脚本从该目录读取 `docs/RFC.md`，使用其锁定依赖构建二进制，并输出实际 Git SHA、RFC 版本和条款行号。

```sh
python3 -B conformance/core-v0.4/check.py /path/to/anix
```

每项用例在源码中标注 RFC 编号和预期结果。[条款清单](tests/rfc-requirements.tsv) 反向记录原文锚点、具体行为及测试名。检查器逐项核对两个方向，运行用例并检查标记的断言是否执行。Tree WAL 用例在私有临时目录中运行本地 Mock Provider。`aclr` 的命令行为来自应用检出目录的 `docs/RUNTIME.md` §5，其输出帧按 Core RFC §6.2 检查。

`RFC-ASSERT` 标记放在独立断言语句的上一行。测试调用局部函数时，函数内的标记归属当前测试。检查器的自测也覆盖把同一个函数交给其他测试调用，以及把不执行的断言和已执行的语句写在同一行。

CI 的 Issue 表在通过数旁给出原报告场景的实测结果。只有用例通过、标记断言均已执行且条款关联到该 issue 时，才会发布该项观察。例如，#40 可以同时显示折叠节点、Trace 和重放一致，以及原报告期望的第一条摘要仍然缺失。分母取通用、Linux 系统调用和静态构建三个清单中关联到该 issue 的所有用例。作业只运行其中一部分时，“本次未选”一栏链接到其余用例。

`Current Core conformance` 在一次 CI 运行开始时解析 `main` 的 SHA，Linux、macOS 和原生 Windows 使用同一次提交。Windows 作业验证 Maildir 客户端的退出码、回复字节、超时和临时队列清理，也用原生进程从 v0.3 历史 WAL 的两个兄弟叶分别分叉两级，核对父文件可达性和选支摘要。用 `--cases <测试方法名> ...` 可以在本地复跑指定用例及其 RFC 断言。测试分支根目录的旧版 CI 和索引仍用于追溯 [v1.2.0-rfc 基线](https://github.com/Luthics/anix/tree/83522992ad7b99bea8738c46e94afe0347a0e64b/tests)。当前清单仅统计已经迁移或新增的用例。

Provider 配置用例在 Linux、macOS、原生 Windows 上编译同一个标准库离线驱动，直接保存收到的 stdin 原始字节。16 组输入独立选择 Provider 和模型来自哪一层，核对实际驱动、模型、地址、合成密钥、超时和参数。CLI 字面量用例对照 JSON 与字符串类型，宽整数按十进制精确比较，已发现相邻值在发送前合并的问题。[#149](https://github.com/Luthics/anix/issues/149)

重复选项分别用无 Frontmatter 脚本和有较低层配置的脚本运行，CI 列出两种排列实际得到的退出码或值。同层冲突的规则继续由 [#27](https://github.com/Luthics/anix/issues/27) 跟踪。

自动折叠用例把首轮工具产生的同一段历史分别交给外部程序和内置摘要 Provider，逐字段对齐三条历史消息，并在 CI 中列出额外的摘要指令。全量压缩用例则从同一份 WAL 触发阈值，交叉验证内联提示、存在或缺失的提示文件、两项并存时的诊断阶段，以及实际收到的提示标记。另有原生用例将 oneshot 和 coprocess 驱动分别用作摘要及普通推理，两次互换角色，核对禁用压缩时只有一次普通请求，以及恢复压缩后提示文件只送达摘要驱动。[尾部指令 #42](https://github.com/Luthics/anix/issues/42) · [全量压缩配置 #116](https://github.com/Luthics/anix/issues/116)

折叠摘要分两个入口验证。参考 `aclr -t` 测试读取实际发布的 JSONL，核对参数省略、空白和带首尾空白的正文。Core 测试让外部工具直接发送控制帧，并由独立压缩器记录调用，对照工具结果、WAL 和下一轮模型输入。CI 分别列出 JSON `null`、字符串 `"null"` 和缺失字段的实际行为。[#41](https://github.com/Luthics/anix/issues/41)

Maildir 启动用例让真实参考适配器向环回端点发出初始请求，暂停应答后才启动 `anix send --wait`。初始请求成功时，等待方只收到随后邮件循环的正文。初始请求失败时，检查已发布信件的原始字节，再用原 WAL 和队列重启并验收同一等待方的回信。这两个用例也在原生 Windows 上运行。POSIX 用例另用真实 msh 在初始工具调用中直接写 `tmp/`、同步并改名，分别验证预建和全新目录。全新目录的用例报告工具实际遇到的就绪状态，并检查交付、WAL 与归档是否一致。首次工具调用时的目录就绪期限仍由 [#21](https://github.com/Luthics/anix/issues/21) 跟踪。

参考 Responses 适配器允许本地免鉴权端点。显式设置 `api_key_env = ""` 和 `api_key = ""` 时，`--doctor` 和实际推理都能通过，发往 `/v1/responses` 的请求省略 `Authorization`。填入合成密钥后，同一端点收到一条 Bearer 授权头。这个用例同时运行 oneshot 和 coprocess。[#4](https://github.com/Luthics/anix/issues/4)

每个平台运行结束后，CI 摘要按条款清单中的 issue 编号列出对应的用例和源码链接。只有整个用例通过、所有子测试成功且每条标记断言都执行，才计为通过。同一个 issue 经多个条款关联到同一用例时只计一次。判断能否关单时，还需核对用例是否覆盖原单的复现条件。

§1.3 四层边界、§3.3 Frontmatter、§4.1 外部 FD、§4.2 Shell 子进程 FD、§5.3 信号和 §5.4 退出码的表格以每一行完整原文为锚。即使测试和索引同时漏写，新增表行也会让 CI 失败；现有表行的默认值、类型或约束变更后，也需复核该行断言。字段行为通过实际 Provider 请求、Trace、WAL 或进程输出验证。

§1.2、§1.4 及 Runtime §1 的列表项采用同一检查。隔离部署只复制 Core 二进制，用独立的规则包装器、Shell、Provider、压缩器和钩子，通过真实工具帧触发压缩。前置钩子在两个阶段都变换实际 IR。FD 用例在同一轮验证外部输入、Trace、子进程侧信道及脚本自己的重定向各自独立。

输入 EOF 用例保持两个写端在线，在 Core 实际取走前缀后再发送剩余 UTF-8 字节。输出用例由本地 Provider 在首段与终止帧之间等待测试放行，通过真实 Trace 确认 Core 已收到首段，再观察两种 Shell 模式的 stdout。工具钩子用真实阻塞进程测量未覆盖的 10 秒默认值。Linux 由系统调用记录和进程内标记验证 SIGINT、SIGTERM 的进程组转发、期限与强杀，还检查退出通知和 WAL 锁。

Provider 清理用例分别在 Core 已读取半截应答以及已观察到 stdout EOF 时中断。Linux 对照原生等待及只针对受测进程注入的 `pidfd_open` ENOSYS、EPERM，核对三秒升级上限、半成品丢弃、通知及锁释放。测试先记录期限内的结果，再清理超时的夹具进程。[#35](https://github.com/Luthics/anix/issues/35) [#48](https://github.com/Luthics/anix/issues/48)

另一个用例在 Core 已实际读取 fd 4、写端仍在线时发送信号，要求进入统一退出流程。当前应用漏发通知，见 [#101](https://github.com/Luthics/anix/issues/101)。原始 PTY 单独检查 stderr 的思考摘要、中间文本、工具诊断和 ANSI `[usage]` 行；相同响应在 quiet 模式下只保留 `ANIX_ERR` 字节。

SIGUSR2 用例在同一常驻进程中检查重复快照、WAL 字节和压缩后的活动 IR。Linux 用系统调用证明暂存文件完整写入并关闭后，才改名发布并在 fd 2 报告。最终 Provider 请求中收到信号的单次运行还有一条回归用例。SIGUSR1 和 Maildir 控制命令对未应答输入的压缩边界，以及单次运行漏发快照，分别见 [#102](https://github.com/Luthics/anix/issues/102) 和 [#103](https://github.com/Luthics/anix/issues/103)。

§3.1 的核心 CLI 选项也按完整原文逐条检查。新增选项、只留下 issue 引用、改用能匹配旧文本片段的短锚点，都会让检查失败。覆盖从实际参数入口验证，并按场景连到同组的 Provider 请求、Trace、WAL 或 Maildir 断言。

§2 的组件路径列表和 §3.2 的脚本格式列表同样采用完整原文。用例以实际执行结果区分 PATH 中多个候选、不可执行项、私有目录，以及带空格的显式路径。Frontmatter 以原始字节写入脚本，经真实解析后核对模型、YAML 1.2 参数类型及冻结正文。

Core §6.2 的控制帧列表和 Runtime §5 的辅助工具列表采用相同的全文锚点检查。两个文档分别要求真实断言。即使新增帧或工具同时漏写了测试和清单，CI 也会定位到对应原文。

Runtime §3 至 §8 的每条列表项也按全文核对。两个安装、普通请求和本地工具的断言来自通用清单，原生 Linux 的行为及静态发行证据来自对应的平台清单。后台 `msh` 用例直接读取匿名控制管道，并核对默认后台行为和退出文件。审批包装器用同一裁决器实际执行两种期限，只有期限允许时才交付原始参数。

§6.1、§7.2、§8.1、§8.2 和 §8.4 的列表也逐行校验。两个 Provider 模式分别读取真实协议记录，比较工具 schema、可选模型参数、四种消息角色、工具配对及轮次。Trace 用例在收到真实运行事件后关闭管道读端，再让 Provider 完成。Linux 检查缺失和空的工具钩子目录都不会创建额外子进程，且存在脚本时在正确的阶段运行。无效 `cmd` 的处理与协进程信封分别见 [#99](https://github.com/Luthics/anix/issues/99) 和 [#100](https://github.com/Luthics/anix/issues/100)。

§8.2 保留的 Provider 契约通过真实线协议检验。用例逐次核对 1、2、4 秒退避和四次调度的 Trace，并对持续存活的协进程验证无关 SIGCHLD 唤醒。失败尝试的正文、工具和状态与成功应答隔离。协进程在终止帧前 EOF 时应换进程重发相同 IR。WAL 续跑检查同一 Provider 原样接收自己的 `opaque`，换路由时只保留可移植正文。[v0.3.0 §9.2](https://github.com/Luthics/anix/blob/8efec3e9d15fe3967bf6c59d2d898de70bb98893/docs/RFC.md?plain=1#L629) [#45](https://github.com/Luthics/anix/issues/45) [#6](https://github.com/Luthics/anix/issues/6)

用量用例为失败尝试和后续应答分别给出五项已知计数，比较重试成功和最终失败时的运行累计、WAL 与上下文水位。失败用量跨重启如何还原仍需明确。[#8](https://github.com/Luthics/anix/issues/8)

Maildir §4.3 的提交顺序用例在本地 Mock Provider 收到请求后、输出第一个响应前记录队列和 WAL。它能捕获推理完成前误移入 `done/` 的行为。Linux 的附加用例用 `strace` 直接观察同一批次的暂存文件同步、关闭、改名和 WAL 两次同步。运行命令如下。

```sh
python3 -B conformance/core-v0.4/check.py /path/to/anix --linux-syscalls
```

两个环境都校验 [Linux 条款清单](linux/tests/rfc-requirements.tsv) 和测试之间的链接，系统调用用例只在 Linux 上执行。

§4.3.1 至 §4.3.3 的列表项同样以完整原文为锚。CI 合并通用和 Linux 专属清单，检查每个嵌套条目都有断言。恢复用例验证初始参数与多路 FD 在收件前完成提交，也检查跨文件分支只沿选中的父链去重。常驻进程闲置退出时，独立 Mock Provider 须读到 EOF，WAL 须可重新加锁。

同步应答的关联校验和纯控制信回执的规则分别在 [#94](https://github.com/Luthics/anix/issues/94) 和 [#95](https://github.com/Luthics/anix/issues/95) 跟踪。checkpoint 前仍在活跃父链上的邮件被重复执行，回归用例在 [#96](https://github.com/Luthics/anix/issues/96) 跟踪。

查看各小节还有哪些原文行需要核对：

```sh
python3 -B conformance/core-v0.4/check.py /path/to/anix --inventory
```

CI 从 Core RFC 和 Runtime 的全部编号章节提取正文段落、列表项与表格数据行，新增章节也走同一校验。每行必须有完整原文锚点。术语说明、三处栏目引导、标题、示例代码块及附录列作说明或跳过。CI 摘要给出条款、测试和实际断言的链接。行内含多项义务时，需要逐项查看断言。独立适配器用例使用临时进程和合成凭据。参考 Responses 驱动通过环回 HTTP 验收；三个独立 Core 进程共用一份 WAL，核对冻结提示、对话历史和单轮 instructions。

协议问题的跟踪记录见 [回复退出码 #70](https://github.com/Luthics/anix/issues/70)、[零字节静态输入 #71](https://github.com/Luthics/anix/issues/71)、[post-tool 层级归属 #74](https://github.com/Luthics/anix/issues/74) 和 [Shell 返回 75 的处理 #77](https://github.com/Luthics/anix/issues/77)。当前 post-tool 用例按 §7.2 的可执行契约验收。

WAL 恢复用例对含 UTF-8、引号和转义符的真实尾记录枚举每个内部字节截断点，逐次运行 `fsck` 和续跑。另一组用例使用固定种子 17、9407，各执行 18 步选叶、续写和跨文件分叉。预期历史由测试保存的父路径推导；失败输出带种子和步骤，可直接复现。

§5.1 与 §5.2 的每条列表项均以完整原文为锚。恢复用例把实际运行的三工具轮分别截在四个完整记录边界，核对显式选叶、默认回退、下一条记录的父指针和历史前缀。另对有效叶之前的兄弟节点注入拓扑错误，验证全量 `fsck`，并对真实 `branch_base` 和 `checkpoint` 核对未来协议版本的拒绝行为。Linux 通过系统调用偏移核对旧叶回放方向和区间重叠。显式选叶失败仍创建 WAL 的回归见 [#98](https://github.com/Luthics/anix/issues/98)。

分节恢复用例在真实 `session_init`、冻结系统消息、检查点头和摘要的完整行边界截取 WAL。残缺分节可以中止，也可以恢复出完整上下文。用例核对 Provider 实收的窗口，保留完整初始化、完整检查点和旧窗口作对照。分节何时算提交及如何恢复仍由 RFC 明确。[#19](https://github.com/Luthics/anix/issues/19)

压缩用例还在 Provider 读完首份新窗口后强杀 Core，并核对下一进程读到的分节与原始字节。重建钩子失败时，通过真实续跑验证原来窗口仍可用。Linux 记录初始化及检查点在派发前的 WAL 同步，检查 `compact` 事件的两个节点 ID，并在相同同步位置注入 EIO 以验证失败处理。

大整数用例从超过 2^53 以及接近 uint64 上界的相邻叶分别分叉，再验证原文件能精确追加至最后一个可用 ID。ID 耗尽用例比较默认续跑、显式选旧叶和跨文件 fork。另对混合树状与线性记录、带非法父指针的两种树根检验全量检查与回放。[#106](https://github.com/Luthics/anix/issues/106) [#108](https://github.com/Luthics/anix/issues/108) [#107](https://github.com/Luthics/anix/issues/107)

[历史 WAL 夹具](fixtures/wal-history/) 来自真实旧二进制与离线 Mock Provider。对应源码为 [v0.1.2（当时文档标为 v1.1.2）](https://github.com/Luthics/anix/tree/1fe40b8f8996bb06a93f660c22f504e27a023f09)、[v0.2.0](https://github.com/Luthics/anix/tree/b51376e7a7e4de620d8c295543b8e65bf6d2abd3) 和 [v0.3.0](https://github.com/Luthics/anix/tree/5403a58af7e1bd182b055030166087cdc078e8aa)。各版本以仓库锁定依赖离线构建，使用 `anix -q -c history.jsonl --no-compact historic.agent -- 'old user input'` 写出初始历史。v0.3 的旧二进制另从 `--leaf 4` 各续写一次以生成兄弟分支。仅将 v0.1.2 冻结提示中的夹具 HOME 替换为固定占位路径。当前 Core 在原有字节后连续续写两次，核对冻结提示、会话标识和活动父链。

崩溃用例在本地 Provider 读完整个请求后通过独立 Unix socket 等待。此时测试强杀接收进程，再对同一 WAL 执行 `fsck` 和续跑，核对崩溃前后两个已完成请求的应答。中途请求的判重与应答边界在 [#69](https://github.com/Luthics/anix/issues/69) 跟踪。Trace 用例同时覆盖读端关闭与读端仍在线但管道已满。后者只要求推理独立结束；丢帧、重连等语义见 [#11](https://github.com/Luthics/anix/issues/11)。

`journal.sock` 的测试按 v0.0.12 参考实现建立 Unix stream 监听器，再按照 §8.4 验收收到的事件。第三方发现该 socket 的规则见 [#78](https://github.com/Luthics/anix/issues/78)。

配置用例用实际 Provider header、Trace 与输出区分四种配置来源；另测环境中的 Trace FD、钩子目录、闲置期限和叶子选择。环境叶子的实现与规范差异见 [#80](https://github.com/Luthics/anix/issues/80)。压缩用例经真实 `aclr -s` 和 `anix send --control compact` 触发，检查摘要请求、WAL checkpoint 和刷新后的系统前缀。

CI 对 §3.4 的每个嵌套列表项核对完整原文及关联断言。用例检查祖先目录中的项目配置只有显式选择才生效，非法合并提前拒绝，且既有 WAL 原始字节保持不变。实际 Shell 用例核对父进程旧 FD 环境变量的清理、可选工具参数的省略与显式 false，以及完整参数 JSON。超时参数在哪一层裁剪见 [#97](https://github.com/Luthics/anix/issues/97)。

批量去抖测试先等待接收进程进入 idle，再分次投递三封邮件并核对一次推理中的文件名顺序和消息 ID。Linux 额外测量默认和显式的去抖间隔，并在同一进程的系统调用记录中追踪两份回复的写入、同步、关闭和发布，直到实际写出 `cycle_end`。终端测试会在 Bash 的前台管道中等到 Provider 读完请求，再从 PTY 发送 Ctrl+C，检查退出通知、终端设置和原 shell 的下一条管道。

编号 `R<章节>-<条目>` 指向应用提交中的 `docs/RUNTIME.md`。参考发行包用例仍须有 Core RFC 的可执行断言，同时把发行包的具体预期连到 Runtime 原文。CI 对 Runtime §2 的 FHS 表也逐行核对。新增数据行需要断言，已有原文锚点变更需要复核。源码安装在私有 HOME 中执行真实 `scripts/install-local.sh`，Cargo 使用已缓存依赖。发布安装执行真实 `install.sh`，下载命令只返回由同一应用提交的二进制生成的本地归档和校验文件。两个入口都验证公开命令、私有组件、Provider 链接和前置钩子。已安装的包装器运行本地工具，系统提示通过离线 Provider 检查。

安装模板、自检连通性与异常运行目录的跟踪记录分别见 [#7](https://github.com/Luthics/anix/issues/7)、[#31](https://github.com/Luthics/anix/issues/31) 和 [#81](https://github.com/Luthics/anix/issues/81)。

参考 `msh` 用例在实际 Shell 后代和下一份 Canonical IR 中核对非交互环境、独立进程组、ANSI 与 CR 清洗、二进制抑制和输出折叠的等值与超限边界。另以真实信号和文件锁核对超时清理，以一条超过 36 KB 的本地命令验证实际 reaper 的退出记录、Maildir 回信和租约释放。参考 `anix-approve` 用例覆盖拒绝模式、外部裁决器及真实控制终端的放行、拒绝和编辑。跟踪记录见 [reaper 正文 #82](https://github.com/Luthics/anix/issues/82) 和 [控制字节抑制 #83](https://github.com/Luthics/anix/issues/83)。

参考 Provider 用例通过环回 HTTP 验收三个真实适配器软链，分别检查认证、SSE 工具分片、使用量、可重试失败和 WAL 重放的签名或加密状态。长工具参数用例按节奏发送分片到 Responses 并延后终止帧，另有保持连接但暂停传输的空闲超时对照。相关记录见 [长工具参数复测 #33](https://github.com/Luthics/anix/issues/33#issuecomment-7324392200) 和 [默认路由头 #84](https://github.com/Luthics/anix/issues/84)。

`aview` 用例通过实际匿名管道核对图片和多页 PDF 的逐帧交付，使用系统安装的 `pdftoppm`、`mutool` 或 `gs` 渲染 PDF。真实 PNG 经 Core 进入三个环回适配器，核对 MIME 筛选、请求中的原始字节、错误重试和 WAL 续跑时的延迟读取。重复、乱序和部分失败的选页行为见 [#54](https://github.com/Luthics/anix/issues/54#issuecomment-7324806861)。`aplan` 验收两种输入格式、清空和控制帧尺寸，再通过 Core 跟踪计划更新及清空，核对 WAL、Provider 上下文和重启后的 Trace。扩展契约见 [#85](https://github.com/Luthics/anix/issues/85)。

前置钩子用例以发行名称链接实际 `anix-hook`，用私有 HOME 观察 Provider 收到的首条系统消息。检查四个钩子的运行顺序和开关、项目规则的去重与字节上限、真实 Git worktree 共享的记忆与截断边界、八处技能目录的优先级和六份内置指南的索引。技能路径重新打开及共享记忆目录的约定分别见 [#62](https://github.com/Luthics/anix/issues/62) 和 [#86](https://github.com/Luthics/anix/issues/86)。

跨文件 WAL 用例覆盖路径中含 `#` 的真实分叉、同名目标争用、多文件与软链环、从旧叶续跑以及分支上的配置变化。工具配对用例对照同一份合成 WAL 的显式选叶与全量检查，跟踪旧分支工具 ID 错配漏报。[#87](https://github.com/Luthics/anix/issues/87)

分叉失败用例还检查目标已被文件、目录或链接占用，以及显式选中非法源节点时的字节保留。祖先尾行损坏时，已有子文件的检查、检视、推理及二次分叉均须失败。恢复祖先原始字节后，子文件继续使用原来固定的较早叶。

Maildir 用例通过独立对端检查取消等待后的目录清理、三种 stdout 契约下的同步答复，以及发送者、关联 ID 和退出值是否进入各自分段。媒体头用例将两张本地 PNG 和一封纯文本信合并成一个用户轮，在 WAL 和实际 Canonical IR 中比较路径引用。[#88](https://github.com/Luthics/anix/issues/88)

租约用例先登记长租约，再登记短租约。按 Trace、实际 Provider 请求和退出状态核对短租约到期、回信迟到与长租约释放。另一个用例暂停 Provider 至期限之后，再投递匹配回信，跟踪推理期间漏掉的到期唤醒。零秒期限和重复 ID 的处理另有规范澄清。[#105](https://github.com/Luthics/anix/issues/105) [#104](https://github.com/Luthics/anix/issues/104)

Linux 系统调用套件还核对实际工具进程加载 Landlock 后的文件访问。测试用私有目录分别验证 cwd、XDG 运行目录和 `/tmp` 可写，以及普通路径的只读行为。另用 `strace` 仅在受测实例模拟内核返回 `ENOSYS`，覆盖 best-effort 降级和 strict 中止。

同一 Linux 套件用临时文件变换实际 `st_uid`，对照当前用户、root 与外来 UID，检查三个钩子阶段、Provider 和外部压缩器的 `StrictModes`。用例保持文件模式不变，运行结束后恢复夹具属主。以普通用户运行时，夹具创建使用 `sudo -n chown`。

静态发行用例在原生 x86_64 与 aarch64 Linux 构建同一应用提交。每个发行 ELF 都检查机器类型、可加载段和可执行位，排除解释器与动态依赖，并实际启动静态 `anix --version`。本机复测需要对应的 Rust musl target、`musl-gcc` 与 `readelf`。

```sh
CC_x86_64_unknown_linux_musl=musl-gcc python3 -B conformance/core-v0.4/check.py /path/to/anix --musl-target x86_64-unknown-linux-musl
CC_aarch64_unknown_linux_musl=musl-gcc python3 -B conformance/core-v0.4/check.py /path/to/anix --musl-target aarch64-unknown-linux-musl
```

`asub` 用例从真实 Core 工具调用分别启动同步、跨 WAL 分叉和后台子进程。父子使用独立的本地 Provider 请求记录。后台子 Provider 通过套接字暂停，直到父进程已带活跃租约跨过空闲期限才放行，再核对 Maildir 通知、Trace、WAL 和实际日志。生命周期扩展及父会话变量的对外契约分别在 [#91](https://github.com/Luthics/anix/issues/91) 和 [#92](https://github.com/Luthics/anix/issues/92) 跟踪。

尾部折叠由真实 `aclr -t` 经 Core 控制管道发起，并对照手工和自动摘要、工具对齐、检查点范围以及外部压缩器的实际输入与失败反馈。嵌套折叠用已知五字段用量逐项核对累计账目，同一 WAL 重启三次比较原始叶与两次折叠后的历史。同一个 Shell 工具调用还会分别单发和连续写入 t3、t1 两条合法帧，再颠倒顺序。测试保存写入管道的原字节，对照每个实际提交的 WAL 节点、对应 Trace、下一轮模型窗口和独立进程的重放。CI 另列原单期待的两个摘要是否按顺序落盘。[多帧问题 #40](https://github.com/Luthics/anix/issues/40) · [非法范围反馈 #3](https://github.com/Luthics/anix/issues/3)
