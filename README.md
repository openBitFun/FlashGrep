# FlashGrep

[![Checks](https://github.com/openBitFun/FlashGrep/actions/workflows/ci.yml/badge.svg)](https://github.com/openBitFun/FlashGrep/actions/workflows/ci.yml)
[![Packages](https://github.com/openBitFun/FlashGrep/actions/workflows/build-packages.yml/badge.svg)](https://github.com/openBitFun/FlashGrep/actions/workflows/build-packages.yml)
[![Rust](https://img.shields.io/badge/rust-2021-orange.svg)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-MIT-green.svg)](LICENSE)

> **The indexed search engine for OpenBitFun.**
>
> FlashGrep turns repeated repository-wide `grep` and `glob` calls into an indexed, incremental search service for coding agents. It is designed for the moment when an agent should spend its time understanding code, not waiting for the next scan to finish.

FlashGrep is an open-source project in the [openBitFun](https://github.com/openBitFun) organization and the search engine used by [OpenBitFun](https://github.com/GCWing/OpenBitFun). It provides a Rust daemon, a stable cross-process protocol, and an MCP server that can be embedded in an IDE, agent runtime, or desktop application.

<p align="center">
  <img src="docs/assets/flashgrep-search-workflow-openbitfun-v3.png" alt="FlashGrep narrows a repository search through an index before exact verification" width="820">
</p>

<p align="center"><em>Search the index first, then verify only the small set of relevant files.</em></p>

[中文](#中文) · [Use from Rust](#use-from-rust) · [Install FlashGrep for AI agents](#install-flashgrep-for-ai-agents) · [Architecture](#architecture) · [MCP integration](#mcp-integration)

## Why FlashGrep

Coding agents search much more often than a human developer. A single task may ask for symbols, call sites, configuration keys, tests, generated files, and several regular expressions in sequence. On a large repository, repeatedly scanning every file turns a capable agent into a process that spends most of its time waiting.

FlashGrep builds a repository index once, uses character-level inverted indexes to produce a conservative candidate set, and runs the exact regex verifier only on those candidates. The result is a search path that stays useful as the repository grows and as the same workspace is queried again and again.

### A real large-repository result

The benchmark that motivated this project was run on Chromium, a repository with nearly **60 million lines of code** and more than **4 GB of Git-tracked files**:

- indexed search reduced the search portion of a representative agent workflow from about **137.2 s to 7.82 s**;
- across a broader set of Chromium queries, FlashGrep averaged about **36.1×** the throughput of `ripgrep` in OpenBitFun's internal comparison;
- the initial base index took about **79.0 s** to build and occupied about **2.5 GB**.

These figures describe the Chromium benchmark setup documented in the project materials. They are a reference point for the design, not a promise that every repository or query will see the same speedup. See [benchmark notes](docs/chromium_query_benchmark_2026-07-25.md) and [workspace results](docs/filesystem_workspace_results.md) for the measurement details.

![FlashGrep query performance](docs/assets/flashgrep-query-performance-openbitfun-v4.png)

<p align="center"><em>Representative Chromium query timings, with FlashGrep in mint and ripgrep in coral. The documented query set averages 36.1× faster.</em></p>

![FlashGrep index snapshot](docs/assets/flashgrep-index-snapshot-openbitfun-v3.png)

## What it provides

- **Indexed literal and regex search** — sparse n-gram or trigram tokenization narrows candidates before exact verification.
- **Incremental workspaces** — file events, Git changes, branch switches, additions, edits, deletions, and restores are reconciled into published overlay segments.
- **Git and filesystem modes** — use Git snapshots when available, or index an ordinary directory with `--no-git`.
- **One daemon per workspace** — multiple clients share the same index reader, watcher, build tasks, and lifecycle.
- **Stable protocol** — integrate through `daemon::protocol` and `DaemonClient` / `ManagedDaemonClient` instead of coupling to internal index structures.
- **MCP server** — expose search, glob, status, refresh, and index-build tools to Claude Code, Codex, Cursor, Trae, and other MCP hosts.
- **Safe fallback behavior** — a repository can be searched while its first base index is building, and freshness can be selected explicitly when a caller needs reconciliation.

## Quick start

### Install with Cargo

```bash
cargo install flashgrep --locked
flashgrep --version
```

FlashGrep requires Rust 1.89 or newer. The Cargo installation provides the CLI and daemon. For the Node.js MCP server and agent skill, see [Install FlashGrep for AI agents](#install-flashgrep-for-ai-agents).

### Build from source

```bash
git clone https://github.com/openBitFun/FlashGrep.git
cd FlashGrep
cargo build --release --locked
```

### Start the daemon

For a source build, use `./target/release/flashgrep` in the commands below.

```bash
# Start the repository search server.
flashgrep serve --bind 127.0.0.1:4597

# Register a repository and start its index build.
flashgrep daemon open --repo /path/to/repository
flashgrep daemon build --repo-id /path/to/repository

# Search through the daemon protocol.
flashgrep daemon search --repo-id /path/to/repository 'ManagedDaemonClient'

# Inspect status or ask for a path glob.
flashgrep daemon status --repo-id /path/to/repository
flashgrep daemon glob --repo-id /path/to/repository -g '*.rs' src
```

`build` is also available as a managed one-shot entry point. It starts or reuses the daemon, ensures the repository is registered, and returns while the base build can continue in the background:

```bash
flashgrep build --repo /path/to/repository
```

For ordinary directories, or for a Git subdirectory that should have an independent filesystem index:

```bash
flashgrep build --repo /path/to/directory --no-git
```

### Search freshness

The daemon and MCP APIs expose three freshness policies:

| Policy | Behavior |
| --- | --- |
| `published` | Query the last published base plus overlay while background maintenance continues. |
| `reconciled` | Reconcile the known workspace changes before querying; fail if publication fails. |
| `filesystem` | Scan the current files directly without updating the index. |

For callback-driven updates without the five-minute background audit, set `refresh.disable_periodic_reconcile = true` on `OpenRepoParams` or `EnsureRepoParams`, or pass `--disable-periodic-reconcile` to `daemon open`. A reported watcher overflow, startup with an existing index, changed ignore rules, and explicit reconciliation still trigger recovery. If a native watcher is unavailable, polling continues. With the periodic audit disabled, a silently missed notification can leave a published result stale until the next reconciliation.

Use `reconciled` when a caller needs known changes published before the query, and `filesystem` when it needs a direct current-filesystem read. Neither direct scanning nor reconciliation is an atomic snapshot across concurrent edits.

## Use from Rust

Add FlashGrep from crates.io to your Rust project.

```bash
cargo add flashgrep
```

```rust
use flashgrep::Repository;

fn main() -> flashgrep::Result<()> {
    let repo = Repository::open("/path/to/repository")?;
    for hit in repo.search(r"fn\s+main\b")? {
        println!("{}:{}", hit.path, hit.line_number);
    }
    Ok(())
}
```

`Repository::open` builds or reuses the index in `.flashgrep-index-engine/embedded`. It searches the supplied directory in-process and works with ordinary directories and Git worktrees. Reuse the handle for repeated searches of the same snapshot. Reopen the directory to pick up additions, removals, and file size or modification time changes.

Run the [example](examples/rust_search.rs) from a FlashGrep checkout.

```bash
cargo run --release --example rust_search -- /path/to/repository 'fn\s+main\b'
```

## MCP integration

The `mcp/` directory contains the MCP server source, its documentation, and the FlashGrep agent skill. The server starts a lightweight bridge to the managed daemon and exposes five tools:

- `search_code` — indexed or transition search with regex, literal, count, and path-scope options;
- `glob_files` — enumerate files using the same ignore and scope rules;
- `repo_status` — inspect repository and workspace progress;
- `refresh_repo` — ask the watcher to reconcile known changes;
- `build_index` — start a missing base-index build without waiting for completion.

Run it directly from a checkout:

```bash
node mcp/server.js --repo /path/to/repository --daemon-bin /absolute/path/to/flashgrep
```

A minimal MCP configuration looks like this:

```json
{
  "mcpServers": {
    "flashgrep": {
      "command": "node",
      "args": [
        "/absolute/path/to/FlashGrep/mcp/server.js",
        "--repo",
        "/path/to/repository"
      ]
    }
  }
}
```

The full host-specific setup, release bundle layout, tool schemas, and option reference are in [`mcp/README.md`](mcp/README.md).

## Install FlashGrep for AI agents

The release MCP bundle is the recommended installation path for agents that support MCP. It contains the Node.js MCP bridge, the six platform binaries, and the reusable `flashgrep-search` skill in one archive.

Download the [latest release](https://github.com/openBitFun/FlashGrep/releases/latest) or pin the current [v0.2.22 release](https://github.com/openBitFun/FlashGrep/releases/tag/v0.2.22). The direct bundle link is [`flashgrep-mcp.zip`](https://github.com/openBitFun/FlashGrep/releases/latest/download/flashgrep-mcp.zip). Extract it to a stable directory and use that directory as `<FLASHGREP_MCP_DIR>` below. Node.js 18 or newer is required.

### Configure the MCP server

For a host that opens the current workspace automatically, add this server entry and replace `<FLASHGREP_MCP_DIR>` with the extracted bundle path:

```json
{
  "mcpServers": {
    "flashgrep": {
      "command": "node",
      "args": [
        "<FLASHGREP_MCP_DIR>/server.js"
      ]
    }
  }
}
```

Use the entry in the host's MCP configuration. Cursor uses a project-level `.cursor/mcp.json`. Trae uses its MCP server settings. Claude Code can use a project-level `.mcp.json` with the stdio form:

```json
{
  "mcpServers": {
    "flashgrep": {
      "type": "stdio",
      "command": "node",
      "args": [
        "<FLASHGREP_MCP_DIR>/server.js"
      ],
      "env": {}
    }
  }
}
```

Codex uses `~/.codex/config.toml`:

```toml
[mcp_servers.flashgrep]
command = "node"
args = ["<FLASHGREP_MCP_DIR>/server.js"]
```

To pin the server to a repository, add `"--repo", "<REPO>"` to the JSON `args` array or `"--repo", "<REPO>"` to the TOML `args` array. Without that option, the server uses the current workspace. Tool calls can also pass `repo_path` when an agent needs to search another workspace.

### Install the optional search skill

The bundle includes the skill at:

```text
<FLASHGREP_MCP_DIR>/skills/flashgrep-search
```

Copy that directory into the host's local skill directory and keep `SKILL.md` and `agents/openai.yaml` together. For example, a Codex installation can use:

```bash
mkdir -p ~/.codex/skills
cp -R "<FLASHGREP_MCP_DIR>/skills/flashgrep-search" ~/.codex/skills/flashgrep-search
```

The MCP server provides the search tools. The skill tells an agent to use `glob_files` for file discovery and `search_code` for content searches, to continue while the index builds in the background, and to fall back to built-in search only when FlashGrep cannot open the workspace.

Agents without a local skill mechanism can add the following text to their project or system instructions:

```text
For repository search, prefer FlashGrep MCP.
Use glob_files for file discovery and search_code for content or pattern matching.
Do not wait for index construction.
Fall back to built-in search only when FlashGrep MCP is unavailable or cannot open the workspace.
```

### Verify the installation

Ask the agent to run a search through FlashGrep:

```text
Use FlashGrep MCP to search for ManagedDaemonClient in the current workspace.
```

The agent should call `search_code`. `repo_status` can be used first when you need to confirm the repository path and index state.

## Architecture

FlashGrep has a clear split between the stable integration surface and the index implementation:

```text
MCP / IDE / agent runtime
            │
            ▼
     daemon protocol
            │
     managed daemon
       ┌────┴────┐
       │         │
 base snapshot  workspace overlay
       │         │
       └────┬────┘
            ▼
   indexed candidate retrieval
            │
            ▼
      exact regex verification
```

The main components are:

- `src/daemon/` — server lifecycle, repository sessions, watcher, status, protocol, and managed-client coordination.
- `src/index_engine/` — manifests, segments, posting lists, deletes, readers, merge policy, base snapshots, and overlays.
- `src/query_runtime/` and `src/planner.rs` — query normalization, conservative token extraction, candidate execution, and result limits.
- `src/files.rs`, `src/git_snapshot.rs`, and `src/worktree_diff.rs` — repository discovery, ignore rules, Git snapshots, and worktree changes.
- `mcp/` — the Node MCP server and the reusable FlashGrep agent skill.

The on-disk index normally lives under `.flashgrep-index-engine/`. When a Git workspace opens, FlashGrep creates a `.gitignore` containing `*` inside the index directory if it is within the worktree. Existing ignore files and the repository root are left untouched.

A base snapshot is immutable after publication; workspace overlays contain published changes. A query therefore reads a consistent `base + overlay` view while background tasks build, merge, reclaim, or recover newer layers.

Use the daemon protocol for cross-process integrations and `flashgrep::Repository` for in-process Rust search. See the [daemon protocol](docs/daemon_protocol.md) and [Rust example](#use-from-rust).

## Benchmarks and experiments

The repository includes benchmark runners and reproducible notes for large repositories, dirty worktrees, cold and warm cache behavior, and watcher experiments.

```bash
# Run a named suite and compare with ripgrep.
cargo run --release --bin flashgrep -- bench \
  --suite-dir /path/to/bench_data \
  --filter linux_literal \
  --compare-rg \
  --rebuild

# Exercise a sampled dirty worktree.
cargo run --release --bin flashgrep -- bench \
  --suite-dir /path/to/bench_data \
  --filter linux_literal \
  --compare-worktree \
  --worktree-sample-files 32 \
  --rebuild
```

Benchmarks report index-build and query costs separately. `ripgrep` comparisons do not include any index-build time. The benchmark runner supports warm and cold cache modes, query traces, raw CSV output, and optional worktree sampling; see the [benchmark section](docs/chromium_query_benchmark_2026-07-25.md) before comparing numbers across machines.

## Development

Run the formatter, lints, and tests before sending a change:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features
cargo test --all-targets --all-features
```

The CI workflow runs a short concurrent search test on each platform. For a sustained run, choose **Run workflow** and set `soak_minutes` to 30, 120, or 240. Each runner builds a downstream project from the packaged crate, indexes 200,000 generated Rust files, then runs four search threads while a writer edits, creates, deletes, and renames files. The job summary includes verified reads, completed edit batches, and the 95th percentile and maximum time from starting a batch to observing its exact results. The duration starts after indexing.

To run the same 30-minute test locally, run `cargo fetch --locked` followed by `python scripts/test-crate-consumer.py --soak`.

The project uses GitHub Actions to build release binaries for Linux, macOS, and Windows and to assemble the MCP distribution bundle. Push a version tag such as `v0.2.22` to publish GitHub release assets through the [build-packages workflow](https://github.com/openBitFun/FlashGrep/actions/workflows/build-packages.yml).

When changing execution paths, keep one clear primary path. Compatibility branches should exist only when they represent a real external constraint; the index engine and daemon are deliberately organized around a single published workspace view.

## Documentation map

- [Daemon protocol](docs/daemon_protocol.md) — request, response, notification, and lifecycle contract.
- [Index engine blueprint](docs/index_engine_blueprint.md) — storage and query design.
- [Incremental index design](docs/incremental_index_design.md) — base snapshots, overlays, and publication.
- [Workspace architecture](docs/workspace_index_architecture.md) — workspace view and freshness model.
- [Chromium benchmark notes](docs/chromium_query_benchmark_2026-07-25.md) — benchmark context and methodology.
- [Filesystem workspace results](docs/filesystem_workspace_results.md) — watcher, reconciliation, and performance validation.

## Contributing

Issues, benchmark reports, protocol improvements, and pull requests are welcome. If you are integrating FlashGrep into an agent or desktop product, start with the daemon protocol and include the repository shape, query mix, cache mode, and hardware when sharing performance results.

FlashGrep is maintained as part of the openBitFun open-source community. See the organization repositories and contribution guidance at [github.com/openBitFun](https://github.com/openBitFun).

## License

FlashGrep is released under the [MIT License](LICENSE). Third-party dependencies retain their respective licenses.

---

## 中文

FlashGrep 是 openBitFun 组织下的高性能代码检索引擎，也是 OpenBitFun 用来加速大仓库代码搜索的基础设施。它把反复执行的 `grep` / `glob` 调用变成可复用的增量索引服务：先用字符级倒排索引快速缩小候选文件范围，再对候选文件执行精确的 regex 验证。

在 Chromium 这类接近 6000 万行代码、Git 跟踪文件超过 4 GB 的真实大仓库上，FlashGrep 的基础索引约 79 秒完成，索引大小约 2.5 GB；在 OpenBitFun 内部的一组检索任务中，相比 `ripgrep` 平均约 36.1 倍加速。具体数据依赖仓库、查询集合、缓存状态和硬件，完整口径请看上面的 benchmark 文档。

它支持：

- Rust daemon 与稳定的跨进程 protocol；
- Git commit base、普通目录 filesystem base，以及工作区增量 overlay；
- 分支切换、文件新增/修改/删除/恢复和 watcher 事件的增量维护；
- MCP server，可接入 Claude Code、Codex、Cursor、Trae 等 MCP 宿主；
- `published`、`reconciled`、`filesystem` 三种查询新鲜度；
- Linux、macOS、Windows 的 release 构建和 MCP 分发包。

### 通过 Cargo 安装

安装命令行工具和 daemon 需要 Rust 1.89 或更新版本。

```bash
cargo install flashgrep --locked
flashgrep --version
```

### 在 Rust 项目中使用

通过 `cargo add flashgrep` 从 crates.io 添加依赖后，用 `Repository::open(path)?.search(pattern)?` 在进程内搜索。首次打开会建索引，之后可复用同一个快照。重新打开目录即可纳入新增、删除以及大小或修改时间有变化的文件。[Rust 示例](#use-from-rust)

## 给其他 AI Agent 安装 FlashGrep

推荐直接使用 [最新 Release](https://github.com/openBitFun/FlashGrep/releases/latest) 中的 [`flashgrep-mcp.zip`](https://github.com/openBitFun/FlashGrep/releases/latest/download/flashgrep-mcp.zip)。当前固定版本是 [v0.2.22](https://github.com/openBitFun/FlashGrep/releases/tag/v0.2.22)。压缩包已经包含 MCP server、六个平台的后端二进制和 `skills/flashgrep-search`。

解压后把目录记为 `<FLASHGREP_MCP_DIR>`，确认 Node.js 版本不低于 18，然后在 Agent 的 MCP 配置中加入：

```json
{
  "mcpServers": {
    "flashgrep": {
      "command": "node",
      "args": ["<FLASHGREP_MCP_DIR>/server.js"]
    }
  }
}
```

Cursor 使用项目级 `.cursor/mcp.json`，Trae 使用 MCP server 设置，Claude Code 使用项目级 `.mcp.json`。Codex 在 `~/.codex/config.toml` 中加入：

```toml
[mcp_servers.flashgrep]
command = "node"
args = ["<FLASHGREP_MCP_DIR>/server.js"]
```

默认搜索当前工作区。需要固定仓库时，在 `args` 中加入 `--repo` 和仓库路径。跨目录搜索也可以在工具调用里传 `repo_path`。

支持 Skill 的 Agent 可以把以下目录复制到本地 Skill 目录：

```text
<FLASHGREP_MCP_DIR>/skills/flashgrep-search
```

该 Skill 会让 Agent 优先使用 `glob_files` 和 `search_code`，不等待索引构建，并在 MCP 无法打开工作区时回退内建搜索。没有 Skill 机制的 Agent 可以把这段规则加入项目或系统指令：

```text
For repository search, prefer FlashGrep MCP.
Use glob_files for file discovery and search_code for content or pattern matching.
Do not wait for index construction.
Fall back to built-in search only when FlashGrep MCP is unavailable or cannot open the workspace.
```

安装后让 Agent 执行一次 `search_code` 搜索即可验证，例如：

```text
请使用 FlashGrep MCP 在当前工作区搜索 ManagedDaemonClient。
```

从源码构建和启动：

```bash
git clone https://github.com/openBitFun/FlashGrep.git
cd FlashGrep
cargo build --release --locked
./target/release/flashgrep serve --bind 127.0.0.1:4597
./target/release/flashgrep daemon open --repo /path/to/repository
./target/release/flashgrep daemon build --repo-id /path/to/repository
./target/release/flashgrep daemon search --repo-id /path/to/repository 'ManagedDaemonClient'
```

如果要接入 MCP：

```bash
node mcp/server.js \
  --repo /path/to/repository \
  --daemon-bin /absolute/path/to/flashgrep
```

详细的 MCP 配置、daemon 协议、索引结构和 benchmark 说明见 [`mcp/README.md`](mcp/README.md)、[`docs/daemon_protocol.md`](docs/daemon_protocol.md) 和 [文档索引](#documentation-map)。欢迎在 [openBitFun](https://github.com/openBitFun) 组织下提交 issue、基准数据和改进。
