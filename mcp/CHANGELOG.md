# Changelog

## v0.2.19 - 2026-12-08

- Start the backend during the MCP handshake to reduce first-query latency.
- Bundle FlashGrep v0.2.21 with workspace search and index publication fixes.

## v0.2.18 - 2026-12-05

- Updated the bundled `flashgrep` backend to v0.2.20.
- Published the matching MCP bundle with the current Rust repository search API and index fixes.

## v0.2.17 - 2026-11-16

- Published the OpenBitFun distribution with the current indexed workspace and MCP implementation.
- Added CI coverage for Rust formatting, Clippy, unit and integration tests, MCP checks, and reproducible Linux builds.
- Added benchmark documentation and refreshed the README with OpenBitFun branding and search performance visuals.

## v0.2.16 - 2026-09-01

- Fixed `Too many open files (os error 24)` when a long-lived daemon opened many Git-backed base segments: segment readers now share a lazy, bounded `git cat-file --batch` pool instead of retaining one child process and three pipes per segment.
- Fixed first-time base snapshot builds exceeding low per-process file-descriptor limits: spilled posting buckets now buffer records in 64 KiB batches and briefly open one append handle per flush instead of keeping all 64 bucket files open for every parallel shard.
- Added `FLASHGREP_GIT_BLOB_READER_POOL_SIZE` for explicit reader-pool tuning; the default is four readers and values are capped at sixteen.

## v0.2.15 - 2026-08-18

- Added `RepoStatus.last_maintenance_error`, which reports the failure of the last background base-maintenance task (`advance_base_snapshot` or `compact_base_deltas`). It is written when one of those tasks fails and cleared only when the same kind of work succeeds; the worktree probe never touches it.
- Fixed background maintenance failures being unobservable in practice: they were parked in `last_error`, which the worktree probe shares and every successful probe clears. Probes complete on a seconds timescale — measured at ~3.5 s on v0.2.14 — so a failure reported only there was erased before a status poller on a human timescale could read it.

## v0.2.14 - 2026-08-18

- Cut `open_repo` on a very large repository from seconds to hundreds of milliseconds by mounting the persisted workspace overlay without walking the worktree; the authoritative reconcile now runs on the background maintenance worker (Chromium: 8.5 s to 0.62 s).
- Fixed a clean worktree rebuilding its whole workspace overlay on every open: an empty overlay now persists a manifest carrying its source identity instead of deleting its storage, so the next open reuses it.
- Merged the startup worktree probe into a single `git status` walk when HEAD still matches the base snapshot, replacing the previous `git diff` plus `git ls-files --others` pair; unrecognised output and moved HEADs fall back to the old path.
- Added `RepoStatus.workspace_probe_pending`, which reports that `dirty_files`, `phase`, and the published overlay are last-observed values because a worktree reconcile is still owed. `refresh_repo` remains the way to force an authoritative view.
- Kept queries on the restored overlay while a probe is pending rather than downgrading them to a full `rg` scan.

## v0.2.13 - 2026-08-17

- Fixed an index that stayed permanently invalid after switching Git branches during a base snapshot build: a build that ended without succeeding now hands the repository phase back instead of stranding it mid-build.
- Recovered repositories already stranded in a build or degraded phase through the background workspace probe, which now re-derives the phase from on-disk state rather than refusing to run outside the ready phases.
- Restarted the base snapshot build from `ensure_repo` and from the MCP server when a repository reports building with no task behind it, instead of falling back to `rg` indefinitely.
- Fixed `flashgrep mcp-bridge` timing out when reusing an existing index: the `initialize` handshake is now answered before the repository is opened, so opening a large base snapshot no longer runs inside the client's handshake budget.
- Raised the backend startup budgets and made them configurable through `FLASHGREP_MCP_START_TIMEOUT_MS` and `FLASHGREP_DAEMON_START_TIMEOUT_MS`, and named the former in the timeout error message.

## v0.2.12 - 2026-07-20

- Kept compatible base manifests readable across branch switches instead of invalidating the index or scheduling an automatic full rebuild.
- Added commit-diff base advancement with candidate-manifest CAS activation, delta/delete segments, cancellation, and stale-HEAD rejection.
- Added a bounded persistent HEAD manifest cache so recent branch switch-backs require zero document tokenization.
- Added delta-only compaction and GC roots for current, active-search, and cached manifests without selecting foundation segments.
- Added branch/base/overlay identity, delta metrics, cache count, compaction status, and incremental maintenance configuration to daemon, CLI, and MCP surfaces.
- Reused one managed daemon, index reader, and workspace watcher across MCP processes for the same Git worktree.
- Dispatched MCP JSON-RPC requests concurrently so a slow search no longer blocks unrelated requests.
- Streamed transition `rg` results and terminated the process once the global result limit was reached.
- Serialized base snapshot publication across processes with an OS file lock and made duplicate build requests reuse the active task.
- Reused the canonical Git worktree root index for subdirectory workspaces while keeping search and glob results scoped to the opened subdirectory.
- Made `search_code` start a missing index build in the background and immediately return results through the transition backend.
- Made `build_index` asynchronous and removed the obsolete `allow_scan_fallback` option from the MCP and daemon search interfaces.
- Updated the bundled Agent Skill so index construction is no longer a prerequisite for search.

## v0.2.11 - 2026-07-16

- Reused the canonical root index for monorepo subdirectory MCP sessions while preserving the requested directory scope.
- Returned transition searches immediately through `rg` while a missing base index builds asynchronously.
- Fixed `rg` transition fallback argument ordering and strengthened the Agent Skill to replace built-in repository search.

## v0.2.10 - 2026-06-17

- Updated all bundled `flashgrep` binaries to `0.2.10`.
- Switched the daemon indexed workspace runtime to a Git-only model. Repositories opened through MCP must be non-bare Git worktrees with an existing `HEAD` commit; non-Git directories now fail at tool-call time with an explicit workspace error.
- Fixed repository identity and cache reuse when MCP is launched from a repository subdirectory: `flashgrep` now discovers the canonical Git worktree root before opening a repo, so subdirectory sessions reuse the root `.flashgrep-index-engine` cache instead of creating duplicate per-directory indexes.
- Improved managed daemon state-file resolution so root and subdirectory opens for the same Git worktree connect to the same daemon/index storage.
- Enforced base snapshot identity against the current Git `HEAD`, repository root, and index configuration so stale snapshots from a different checkout or config are not reused accidentally.
- Reworked dirty workspace detection to use Git as the source of truth for tracked and untracked visible paths, reducing filesystem scan fallback logic in the daemon runtime.
- Added a fast path for scoped workspace probes so searches limited to changed subtrees can refresh overlay state without forcing a full worktree probe.
- Clarified MCP/daemon behavior for invalid default repos: initialization and tool listing stay available, while repository validation happens when a tool opens or ensures a repo.
- Reduced duplicated MCP search response text: `content[0].text` now returns a compact human-readable summary and preview while full machine-readable results remain available in `structuredContent`.
- Added MCP `search_code` timing fields (`total_ms`, `open_repo_ms`, `daemon_search_ms`) to help diagnose slow searches from client feedback.

## v0.2.9 - 2026-06-11

- Updated bundled `flashgrep` binaries to `0.2.9`.
- Fixed `global_max_results` handling for `files_with_matches`, `count_only`, and `count_matches` so the limit is applied during indexed verification rather than after results are built.
- Clarified `search_code` option semantics: `global_max_results` caps total returned results for the selected search mode, while `max_count` is a per-file match cap similar to `rg --max-count`.
- Moved default repository warm-up into MCP `initialize`, so workspace overlay refresh happens during startup instead of being charged to the first `search_code` call.

## v0.2.8 - 2026-06-09

- Improved `search_code` results for MCP clients: line-match searches now return grouped file and line-number results, making responses shorter and easier for agents to consume.
- Reduced search response size for large repositories by avoiding unnecessary matched line text in line-match mode.
- Improved result limiting semantics so `global_max_results` applies to the selected search mode more predictably.
- Improved file type filtering: unknown `file_type` values are now treated as file extensions, so filters such as `tsx`, `vue`, or project-specific extensions work more naturally.
- Corrected the MCP server display title to `Flashgrep Search MCP`.
