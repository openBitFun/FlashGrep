#!/usr/bin/env python3
"""Measure the MCP server's cold-start first call against a previous revision.

A real MCP client does not call a tool in the same tick as `initialize`: it sends
`notifications/initialized`, `tools/list`, and then a model decides which tool to
call. This script sweeps that client-side gap and reports the first `tools/call`
latency for two servers: the working tree's `mcp/server.js` and the one at
`--before-ref`. Everything else (binary, corpus, index) is shared, so the only
difference between the two columns is the server's startup lifecycle.

Every cell shuts the workspace daemon down first, so each sample is a real cold
start of one workspace.

Usage:
    python scripts/bench-mcp-coldstart.py --before-ref origin/main
"""

from __future__ import annotations

import argparse
import json
import os
import random
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
STATE_RELATIVE = Path(".flashgrep-index-engine") / "daemon-state.json"
WORDS = (
    "index segment shard manifest overlay delta vocabulary gram interval token "
    "workspace probe refresh build query pattern result corpus document reader "
    "buffer chunk offset length bounds lemma theorem storage ratio"
).split()


def generate_corpus(root: Path, files: int, bytes_per_file: int, seed: int) -> None:
    """Write a deterministic corpus of roughly `files * bytes_per_file` bytes."""
    rng = random.Random(seed)
    root.mkdir(parents=True, exist_ok=True)
    for index in range(files):
        lines: list[str] = []
        written = 0
        while written < bytes_per_file:
            line = " ".join(rng.choice(WORDS) for _ in range(rng.randint(6, 14)))
            lines.append(line)
            written += len(line) + 1
        (root / f"doc-{index:05d}.txt").write_text("\n".join(lines) + "\n")


def daemon_addr(root: Path) -> str | None:
    state_path = root / STATE_RELATIVE
    if not state_path.exists():
        return None
    try:
        return json.loads(state_path.read_text())["addr"]
    except (OSError, ValueError, KeyError):
        return None


def shutdown_daemon(binary: Path, root: Path) -> None:
    """Stop the workspace daemon and wait for it to really be gone.

    Every cell has to start from no daemon at all, and a daemon that survives a
    silent failed shutdown would turn the next sample into a warm one -- the
    column that is supposed to pay for the boot would quietly stop paying for it.
    The daemon deletes its own state file on exit, so its absence is the signal.
    """
    addr = daemon_addr(root)
    if addr is None:
        return
    subprocess.run(
        [str(binary), "daemon", "shutdown", "--addr", addr],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
        timeout=120,
    )
    state_path = root / STATE_RELATIVE
    deadline = time.monotonic() + 10
    while state_path.exists():
        if time.monotonic() > deadline:
            raise RuntimeError(f"daemon for {root} did not shut down; refusing to measure")
        time.sleep(0.1)


def git(root: Path, *args: str) -> None:
    subprocess.run(
        [
            "git",
            "-C",
            str(root),
            "-c",
            "user.name=bench",
            "-c",
            "user.email=bench@example.com",
            *args,
        ],
        check=True,
        capture_output=True,
        timeout=300,
    )


def prepare_corpus(root: Path, binary: Path) -> None:
    """Commit the corpus so the daemon can resolve a workspace root, then index it."""
    subprocess.run(
        ["git", "init", "-q", str(root)], check=True, capture_output=True, timeout=300
    )
    git(root, "add", "-A")
    git(root, "commit", "-q", "-m", "corpus")
    # The daemon this spawns inherits these handles on Windows and keeps them
    # open, so capturing output here would wait for the daemon to exit.
    subprocess.run(
        [str(binary), "build", "--repo", str(root), "--corpus-mode", "ignore"],
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        timeout=1800,
    )
    shutdown_daemon(binary, root)


def read_response(stream) -> dict:
    line = stream.readline()
    if not line:
        raise RuntimeError("MCP server closed stdout before responding")
    return json.loads(line)


def one_run(server: Path, corpus: Path, binary: Path, gap_ms: int) -> dict[str, float]:
    env = dict(os.environ)
    env["FLASHGREP_DAEMON_BIN"] = str(binary)
    started_at = time.perf_counter()
    process = subprocess.Popen(
        ["node", str(server), "--repo", str(corpus), "--daemon-bin", str(binary)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        env=env,
        text=True,
        bufsize=1,
    )
    try:
        process.stdin.write(
            json.dumps(
                {
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "clientInfo": {"name": "bench", "version": "0"},
                    },
                }
            )
            + "\n"
        )
        process.stdin.flush()
        response = read_response(process.stdout)
        if response.get("id") != 1:
            raise RuntimeError(f"unexpected initialize response: {response}")
        initialize_ms = (time.perf_counter() - started_at) * 1000

        def call(request_id: int) -> float:
            call_started_at = time.perf_counter()
            process.stdin.write(
                json.dumps(
                    {
                        "jsonrpc": "2.0",
                        "id": request_id,
                        "method": "tools/call",
                        "params": {
                            "name": "search_code",
                            "arguments": {"pattern": "index", "fixed_strings": True},
                        },
                    }
                )
                + "\n"
            )
            process.stdin.flush()
            body = read_response(process.stdout)
            if body.get("result", {}).get("isError") is True:
                raise RuntimeError(f"search failed: {body}")
            return (time.perf_counter() - call_started_at) * 1000

        if gap_ms:
            time.sleep(gap_ms / 1000.0)
        first_ms = call(2)
        warm = [call(10 + index) for index in range(3)]
        return {
            "initialize": initialize_ms,
            "first": first_ms,
            "warm": statistics.median(warm),
        }
    finally:
        try:
            process.stdin.close()
            process.wait(timeout=60)
        except (OSError, ValueError, subprocess.TimeoutExpired):
            process.kill()


def measure_cell(
    sides: list[tuple[str, Path]],
    corpus: Path,
    label: str,
    gap: int,
    runs: int,
    binary: Path,
) -> dict[str, dict[str, float]]:
    """Interleave every sample of both sides inside one cell.

    A runner drifts over a long job, so running one whole column and then the
    other charges the drift to whichever column ran second -- which is exactly
    what happened on the Windows runner before this interleaved. Alternating at
    run granularity keeps both sides under the same conditions.
    """
    rows: dict[str, list[dict[str, float]]] = {name: [] for name, _ in sides}
    for index in range(runs):
        for name, server in sides:
            shutdown_daemon(binary, corpus)
            time.sleep(1.5)
            started_at = time.perf_counter()
            rows[name].append(one_run(server, corpus, binary, gap))
            print(
                f"{label} {name} gap={gap}ms run {index + 1}/{runs}: "
                f"first {rows[name][-1]['first']:.1f} ms "
                f"({time.perf_counter() - started_at:.1f} s)",
                file=sys.stderr,
                flush=True,
            )
    return {
        name: {
            "initialize": statistics.median(row["initialize"] for row in side_rows),
            "first": statistics.median(row["first"] for row in side_rows),
            "first_min": min(row["first"] for row in side_rows),
            "warm": statistics.median(row["warm"] for row in side_rows),
        }
        for name, side_rows in rows.items()
    }



def materialize_previous_server(before_ref: str) -> Path:
    """Write the previous `mcp/server.js` next to the current one.

    It has to land in `mcp/` so its `require("./package.json")` still resolves.
    """
    source = subprocess.run(
        ["git", "-C", str(REPO_ROOT), "show", f"{before_ref}:mcp/server.js"],
        check=True,
        capture_output=True,
    ).stdout
    target = REPO_ROOT / "mcp" / "server.js.bench-previous"
    target.write_bytes(source)
    return target


def main() -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--before-ref", help="git ref whose mcp/server.js is the baseline")
    parser.add_argument("--runs", type=int, default=5, help="cold runs per cell")
    parser.add_argument(
        "--gaps", default="0,20,40,80,160", help="client gap in ms, comma separated"
    )
    parser.add_argument("--work-dir", help="reuse corpora here instead of a temporary directory")
    parser.add_argument("--binary", help="flashgrep binary (defaults to target/release)")
    parser.add_argument(
        "--summary-title",
        default="cold-start first call",
        help="heading used when GITHUB_STEP_SUMMARY is set",
    )
    options = parser.parse_args()

    binary = (
        Path(options.binary)
        if options.binary
        else REPO_ROOT
        / "target"
        / "release"
        / ("flashgrep.exe" if os.name == "nt" else "flashgrep")
    ).resolve()
    if not binary.exists():
        print(f"missing binary: {binary}", file=sys.stderr)
        return 1

    gaps = [int(gap) for gap in options.gaps.split(",")]
    work_dir = (
        Path(options.work_dir).resolve()
        if options.work_dir
        else Path(tempfile.mkdtemp(prefix="fg-bench-"))
    )
    work_dir.mkdir(parents=True, exist_ok=True)

    corpora = [
        ("1.85 MB", work_dir / "corpus-small", 162, 11_700, 7),
        ("16.9 MB", work_dir / "corpus-large", 1296, 13_000, 11),
    ]
    for _, path, files, size, seed in corpora:
        if any(path.glob("doc-*.txt")):
            continue
        print(f"generating {path} ...", file=sys.stderr)
        generate_corpus(path, files, size, seed)
        prepare_corpus(path, binary)

    current_server = REPO_ROOT / "mcp" / "server.js"
    previous_server = (
        materialize_previous_server(options.before_ref) if options.before_ref else None
    )

    try:
        lines = [
            "| corpus | client gap | first call, spawned on demand "
            "| first call, prewarmed | initialize (before / after) | warm (before / after) |",
            "| --- | ---: | ---: | ---: | ---: | ---: |",
        ]
        sides = [("demand", previous_server)] if previous_server is not None else []
        sides.append(("prewarm", current_server))
        for label, path, _, _, _ in corpora:
            for gap in gaps:
                cell = measure_cell(sides, path, label, gap, options.runs, binary)
                after_row = cell["prewarm"]
                if "demand" not in cell:
                    lines.append(
                        f"| {label} | {gap} ms | — | {after_row['first']:.1f} ms "
                        f"(min {after_row['first_min']:.1f}) "
                        f"| {after_row['initialize']:.1f} ms | {after_row['warm']:.1f} ms |"
                    )
                    continue
                before_row = cell["demand"]
                lines.append(
                    f"| {label} | {gap} ms | {before_row['first']:.1f} ms "
                    f"| {after_row['first']:.1f} ms (min {after_row['first_min']:.1f}) "
                    f"| {before_row['initialize']:.1f} / {after_row['initialize']:.1f} ms "
                    f"| {before_row['warm']:.1f} / {after_row['warm']:.1f} ms |"
                )
            shutdown_daemon(binary, path)
        table = "\n".join(lines)
        print(table)
        summary_path = os.environ.get("GITHUB_STEP_SUMMARY")
        if summary_path:
            with open(summary_path, "a", encoding="utf-8") as summary:
                summary.write(f"## {options.summary_title}\n\n{table}\n\n")
    finally:
        if previous_server is not None:
            previous_server.unlink(missing_ok=True)
        if not options.work_dir:
            shutil.rmtree(work_dir, ignore_errors=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
