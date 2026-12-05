# FlashGrep 架构审查

审查基线为 `06472cd`（0.2.19），日期为 2026-12-05。覆盖 Rust 库、CLI、daemon、MCP 桥接、workspace 发现与发布、索引读写、查询规划、匹配执行和现有测试。验证环境为 macOS arm64、Rust 1.98.1。P1 表示会影响搜索正确性、持久索引可用性或服务实例所有权，P2 表示影响特定调用方式、配置或执行成本。

## 优先处理的发现

### 1. P1 · 正则量词会让预过滤器排除真实匹配

在只有一行 `foooooobar` 的文件里查询 `foo+bar`，ripgrep 命中第 1 行，公开的 `Repository::search` 返回空。通过 daemon 重测，建索引前的 `rg_fallback` 返回 1 行，建好后的 `indexed_clean` 和显式 `filesystem` 都返回 0 行。文件始终相同。索引和 Rust 扫描共用规划逻辑，因此仅比较这两条路径会让测试误判为通过。[Rust 入口](../src/repository.rs#L61) · [扫描侧预过滤](../src/search_engine/scan.rs#L35)

`extract_repetition` 对下界大于零的量词只提取一次子表达式，随后 `concat_parts` 将两侧字面量拼接，得出输入必须含有连续 `foobar` 的错误前提。修复应保留重复边界，只把所有合法匹配都必须包含的片段交给 postings 和行级预过滤器。可用 `+`、`*`、有限重复和捕获组组成一组小样例，以独立匹配器逐行校验。验收条件是每条真实命中都进入候选集合。[量词提取](../src/planner.rs#L127) · [字面量拼接](../src/planner.rs#L213) · [索引候选规划](../src/index_engine/query/planner.rs#L125)

### 2. P1 · 发现阶段可以提前改变已发布查询

在临时源码副本里用现有测试夹具先发布一个包含新词的文件修改，确认 `published` 命中 1 次，把文件还原为 base 内容，然后只生成撤销计划。此时计划尚待应用，`published_revision` 保持原值，但再次查询已返回 0 次。这个用例直接控制发现和发布之间的时序，同样的窗口存在于后台核对与前台搜索之间。[发现阶段](../src/daemon/repo/catalog.rs#L126) · [发布阶段](../src/daemon/repo/overlay.rs#L117)

查询先打开 overlay，再根据 dirty catalog 的当前计数决定是否丢弃它。最后一项修改被发现已还原时，catalog 先归零，已发布 overlay 随即对查询消失。另外，已打开的工作区视图搜索报错时，有分支只用 base 重试，可能把旧内容作为成功结果返回。应由一次发布同时交付 base reader、overlay reader 和对应修订号。查询只固定这份组合，catalog 继续供调度和状态展示使用。验收用例应覆盖最后一个 dirty 文件的撤销，以及发布失败期间读取上一版。[查询选择 overlay](../src/daemon/repo/query.rs#L139) · [仅用 base 的重试](../src/daemon/repo/query.rs#L187) · [已有视图校验](../src/index_engine/workspace/search_view.rs#L167)

### 3. P1 · 已有 base 的全量重建缺少原子发布边界

首次构建用目录 rename 发布。目标目录已存在时，发布改为按 `read_dir` 的顺序合并 staging。同名文件先删除，再复制。这套逻辑也处理 `CURRENT_MANIFEST`、快照元数据和复用的段文件。指针可能先于依赖到位，复制出错或进程中断也可能留下缺失或不完整的文件。构建锁可以串行化构建者，无法恢复上一版被覆盖的文件。这是按代码顺序确认的故障窗口，审查没有做断电实验。[全量重建](../src/index_engine/workspace/base_snapshot.rs#L719) · [目录合并](../src/index_engine/workspace/base_snapshot/build_flow.rs#L465) · [删除后复制](../src/index_engine/workspace/base_snapshot/build_flow.rs#L518)

已有 manifest store 支持用临时文件原子替换当前指针。全量重建可沿用这一机制，先安装不可变段和该代的元数据，复用段保留原文件，完整校验后最后切换一个入口。验收时从“新段已安装”“候选 manifest 已就绪”“切换指针”三个位置中断再打开，每次都应能读出完整的一代。[现有指针切换实现](../src/index_engine/manifest/store.rs#L274)

### 4. P1 · 同一仓库的并发打开可能留下两个运行实例

TCP 连接各自处理请求。同一仓库首次被两个连接打开时，两者都可能在第一次加锁时看到空槽。第二次加锁后直接构造 runtime、启动维护线程和 watcher、插入表项，缺少对该槽位的再次确认。后插入者会覆盖前者，旧 worker 持有自身 runtime 的强引用，后续 `close_repo` 只能找到表中实例。同一位置还在 bootstrap 成功以前就公开了 runtime，初始化错误会把半初始化实例留给后续请求。以上为代码时序分析。[注册流程](../src/daemon/repo/mod.rs#L269) · [worker 所有权](../src/daemon/repo/maintenance.rs#L32) · [关闭流程](../src/daemon/repo/mod.rs#L413)

建议在注册表内为规范化后的 repo 身份预留一个 Opening 槽位，再释放全局锁执行初始化。同仓请求等待同一次初始化，异仓可以独立打开。失败时撤销该槽位并停止已启动的 worker。可用两个连接和一个初始化屏障验证 watcher 启动次数、双方返回状态和关闭后的 worker 数。

### 5. P2 · 不同后端对同一查询选项有不同解释

下表为同一普通目录、同一批文件、同一 daemon 的实测命中行数。每行查询都指定了 `line_matches`，测试过程中没有编辑文件。

| 查询和文件内容 | 建索引前的 rg | 建好后的索引 | 文件系统扫描 | 应得 |
|---|---:|---:|---:|---:|
| `foo+bar` 搜 `foooooobar` | 1 | 0 | 0 | 1 |
| 固定字符串、整词 `needle` 搜 `xneedley` | 1 | 0 | 0 | 0 |
| 忽略大小写的 `sample` 搜 `ſample`（首字符为长 s） | 1 | 0 | 0 | 1 |

第二行的差异来自 rg 参数组装，`--word-regexp` 和 `--line-regexp` 只在非固定字符串分支传入。第三行涉及 Unicode 大小写折叠。Rust verifier 启用了 Unicode，但纯字面量优化只检查查询是否为 ASCII，就启用 Aho–Corasick 的 ASCII 折叠。ASCII 查询仍可能命中非 ASCII 源码。候选筛选、行预过滤和最终 matcher 都需要遵守相同的折叠规则。建议先规范化选项，再从同一语义生成各后端参数，并把上表作为差分测试。[rg 参数](../src/daemon/rg_backend.rs#L367) · [字面量快速路径](../src/query_runtime/literal.rs#L30) · [标准匹配器](../src/query_runtime/shared.rs#L21)

### 6. P2 · glob、冷启动搜索和就绪索引使用不同的文件清单

在一个临时 Git 仓库中，将 `tracked.txt` 写进 `.gitignore`，同时将该文件加入 Git 并提交。建索引前，默认搜索返回 0，`filesystem` 返回 1。完成构建后默认搜索返回 1，两阶段的 `glob` 都漏掉该文件。这会让客户端通过搜索得到一个路径，却无法通过列文件找到它。[工作区清单](../src/daemon/repo/catalog.rs#L386) · [glob 后端选择](../src/daemon/repo/query.rs#L266)

工作区清单会补入符合收录条件的 Git tracked 文件。rg 搜索和 `rg --files` 各自遍历目录，没有使用这份成员信息。建议让三个入口共用相同的文件收录规则，并将临时无索引作为需要不同执行方式的场景。验收应分别覆盖 tracked 且被忽略、untracked 且被忽略、隐藏文件、自定义存储目录和限定子目录。[rg 文件枚举](../src/daemon/rg_backend.rs#L35) · [Git 成员补全](../src/daemon/repo/catalog.rs#L412)

### 7. P2 · 自定义存储目录可以被多个工作区交替覆盖

通过公开 daemon 协议依次为两个普通目录指定同一 `storage_root` 并建索引，两次均返回 `ready_clean`。当时两个已打开的 reader 各自查到了正确文件。关闭并重开第一个工作区后，状态变为 `missing_base_snapshot`。磁盘只保留一个当前 base 入口。MCP 的 `repo_path` 支持逐调用覆盖，启动时指定的全局 `--storage-root` 会继续传给这些调用，因此通过正常配置即可触发。[MCP 参数解析](../mcp/server.js#L571) · [base 目录](../src/index_engine/workspace/base_snapshot.rs#L353) · [overlay 目录](../src/index_engine/workspace/overlay.rs#L699)

建议明确存储根的所有权。如果共用父目录是支持的用法，就以规范化 workspace 身份派生子目录。如果存储根代表一个专属索引，就在第二个 workspace 开始写入前检测并报告冲突。验收时分别重启两个工作区，检查匹配路径和 manifest 身份。

### 8. P2 · managed client 会把业务请求失败当作需要另起 daemon

`try_open_repo` 与 `try_ensure_repo` 先 ping，再执行 workspace RPC，把两阶段的错误合并返回。上层在反复尝试失败后获取启动锁并 spawn，spawn 会删除已有 state file。即使原进程健康，持久的 workspace 打开或构建错误也会进入这条路径。旧进程仍可服务已有连接，原进程退出时还会无条件清理同路径的 state file。这是对错误传播和资源清理的代码推断。[打开与重试](../src/daemon/managed.rs#L134) · [探活与业务 RPC](../src/daemon/managed.rs#L192) · [删除 state file](../src/daemon/managed.rs#L267) · [退出清理](../src/daemon/server/mod.rs#L192)

建议只由端点发现及连接状态决定是否启动。已连接 daemon 返回的 workspace 错误应保留给调用方。退出清理校验该 state file 仍属于本实例。可在健康服务上令一次 workspace 打开持续失败，同时从另一个连接检查原 PID 和端点身份。

### 9. P2 · 文件系统查询的范围过滤发生在全仓枚举之后

显式 `filesystem` 查询已经解析了 `scope.roots`，但执行时调用 `workspace_inventory_paths(None)`。即使只查一个文件，也会先遍历整个工作区、在 Git 模式下核对全量成员，最后才用路径过滤器限制读取内容。索引构建期间的 `reconciled` 也能走到同一路径。对大型仓库，限定目录查询的文件发现成本仍随全仓规模增长。此处确认的是执行路径，实际延迟需要按仓库规模测量。[新鲜度路由](../src/daemon/repo/query.rs#L68) · [扫描循环](../src/daemon/repo/query.rs#L448)

已有 inventory 接口支持限定路径和 Git 成员前缀遍历，可以直接把规范化 roots 传下去。验收时在目标目录之外增加文件，并记录枚举条目数。指定同一目标目录的查询，遍历范围应保持稳定。[限定范围的清单与成员查询](../src/daemon/repo/catalog.rs#L386)

## 模块与数据流

```mermaid
flowchart LR
    MCP["Node MCP"] --> Bridge["Rust stdio bridge"]
    Bridge --> Server["TCP daemon"]
    CLI["CLI / Rust daemon client"] --> Server
    Server --> Service["DaemonService"]
    Embed["EmbeddedSearch"] --> Service
    Service --> Repo["RepoManager / RepoRuntime"]
    Repo --> View["WorkspaceSearchView"]
    Repo --> Scan["文件系统扫描 / rg"]
    Repo --> Build["base 构建与分支推进"]
    Watch["watcher / 周期核对"] --> Catalog["dirty catalog 与增量计划"]
    Catalog --> Overlay["已发布 overlay"]
    Build --> Base["base snapshot"]
    View --> Base
    View --> Overlay
    Base --> Reader["IndexSnapshotReader"]
    Overlay --> Reader
    Simple["Repository"] --> Reader
    Reader --> Plan["查询规划与倒排候选"]
    Plan --> Verify["验证源码与汇总结果"]
```

- **调用边界。** `Repository` 同步构建或复用目录索引，句柄固定一个只读快照。`EmbeddedSearch` 将同一套工作区请求送进进程内的 `DaemonService`。TCP daemon 和 MCP 多出传输、发现与进程管理。三者的打开成本和可见性契约有实际差别。Rust 的旧 `WorkspaceIndex`、`SearchEngine` facade 仍在库中导出并标为 deprecated。[库入口](../src/lib.rs) · [目录快照](../src/repository.rs#L32) · [进程内服务](../src/daemon/embedded.rs#L27)
- **索引边界。** 基线构建按路径分片，segment 存放文档与 postings。manifest 指定活动段和删除段。打开 reader 时登记 lease，GC 可据此保护进程内正在使用的历史段。工作区视图检查 overlay 对应的 base manifest，再按同路径更新和删除标记遮蔽 base。这个边界适合作为查询一致性的唯一入口。[分片与复用](../src/index_engine/workspace/base_snapshot/reuse.rs) · [reader 与 lease](../src/index_engine/reader/index_reader.rs#L194) · [工作区视图](../src/index_engine/workspace/search_view.rs#L167)
- **调度边界。** watcher 提供变化线索，限定或全量核对确定文件集合，catalog 生成待发布操作。发现与落盘各有后台 worker。当前 `RepoRuntime` 同时管理发布 reader、catalog、进度、watcher、任务及多把锁。拆分时最值得先提取的是已发布的工作区视图及其所有权，这直接修复发现 2，也缩小并发推理范围。[runtime 状态](../src/daemon/repo/mod.rs#L606) · [维护线程](../src/daemon/repo/maintenance.rs#L32)
- **架构文档。** README 的工作区架构链接仍指向要求 Git HEAD、以 Git dirty probe 为中心的旧说明。普通目录、可选 Git、三种新鲜度和后台发布已在较新的文件系统架构文档中描述。本次普通目录实测也走通了 daemon 建索引。更新文档入口能避免维护者依赖过期的调用前提。[README 导航](../README.md#L343) · [旧说明](workspace_index_architecture.md#L32) · [当前文件系统架构](filesystem_workspace_architecture.md)

## 验证结果与修复顺序

| 检查 | 结果 |
|---|---|
| `cargo fmt --all -- --check` | 通过 |
| `cargo clippy --locked --all-targets --all-features` | 完成，有 lint 警告 |
| 默认布局查找逻辑下的全量测试 | 首轮库测试 311/321 通过。用 `--no-fail-fast` 再跑，库测试 310/321，四组集成测试共 47/47 通过 |
| 为 benchmark 显式指定 `CARGO_BIN_EXE_flashgrep` | benchmark 子集 14/14 通过。本机 Cargo 将测试程序放在外部构建目录，默认的相邻路径推导找不到 CLI |
| 指定二进制、串行运行全套 | 库测试 319/321、集成测试 47/47 通过。剩余两项为 `watcher_file_events_use_scoped_filesystem_probe` 和 `clean_indexed_search_does_not_schedule_workspace_probe_for_missing_overlay`，分别单跑均通过 |
| 额外验证 | 临时普通目录和 Git 仓库的协议对照、两个工作区共用存储的重开测试、临时源码副本中的 overlay 发布时序断言 |

建议先修复候选漏报和 `published` 读一致性，并把上述反例并入测试。随后统一全量重建的发布点、工作区注册与存储所有权，再收敛 rg、文件系统和索引对查询选项及文件范围的解释。修复结果以命中文件及行号、发布修订和重启后可读的 manifest 验收。本次没有复测 Chromium 吞吐，也没有在 Linux 或 Windows 上运行套件。

## 修复结果

上述九项问题已完成修复。查询规划把必需重复片段分开保留，并让 Unicode 不区分大小写的候选过滤采取保守规则。工作区查询固定使用已发布的 overlay 快照，发布异常时不再退回仅 base 的结果。全量重建先安装分片和元数据，再切换 manifest 指针，段文件名包含索引配置指纹以避免不同配置覆盖同名不可变文件。

仓库打开流程按规范化路径串行化，并在 bootstrap 成功后才注册 runtime、启动 worker。存储根通过带锁的 workspace 身份文件防止跨工作区复用，同时从已有 manifest 迁移身份。rg 固定字符串模式统一传递整词和整行选项，glob 会补入符合收录规则的 tracked 文件，文件系统查询会把限定 roots 传给 inventory。managed client 区分 daemon 探活与 workspace RPC 错误，退出清理会校验 state file 仍属于当前实例。

最终全目标测试使用与本机 Cargo 构建目录对应的 `CARGO_BIN_EXE_flashgrep` 运行，335 个库测试和 47 个集成测试全部通过，示例目标编译通过。`cargo fmt --all -- --check` 和 `git diff --check` 通过。`cargo clippy --locked --all-targets --all-features` 成功退出，仍报告仓库中既有的 lint 警告，本次新增的模式警告已修正。未在 Linux 或 Windows 上运行测试，也未复测 Chromium 吞吐。
