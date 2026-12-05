"""Run the public Rust API tests with the packaged crate as a downstream dependency."""

import argparse
from collections import deque
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

root = Path(__file__).resolve().parents[1]
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--soak", action="store_true", help="run the large concurrent search test")
args = parser.parse_args()
with tempfile.TemporaryDirectory() as tmp:
    consumer = Path(tmp)
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"], cwd=root,
    ))
    target_dir = Path(metadata["target_directory"])
    package, = metadata["packages"]
    subprocess.run(
        ["cargo", "package", "--locked", "--offline", "--no-verify", "--allow-dirty"], cwd=root, check=True,
    )
    archive = target_dir / "package" / f'{package["name"]}-{package["version"]}.crate'
    subprocess.run(["tar", "-xf", str(archive)], cwd=consumer, check=True)
    (consumer / "Cargo.toml").write_text(
        '[package]\nname = "flashgrep-consumer"\nversion = "0.0.0"\nedition = "2021"\n'
        f'[dependencies]\nflashgrep = {{ path = "{archive.stem}" }}\n'
        '[dev-dependencies]\ntempfile = "3"\n', encoding="utf-8",
    )
    (consumer / "tests").mkdir()
    packaged_tests = consumer / archive.stem / "tests"
    for name in ["repository.rs", "embedded.rs"]:
        shutil.copy(packaged_tests / name, consumer / "tests" / name)
    shutil.copytree(packaged_tests / "embedded", consumer / "tests" / "embedded")
    shutil.copy(root / "Cargo.lock", consumer / "Cargo.lock")
    command = ["cargo", "test", "--offline", "--target-dir", target_dir]
    if args.soak:
        command += ["--release", "--test", "embedded", "--", "--ignored", "--exact",
                    "soak::large_repository_concurrent_search", "--nocapture"]
        # Stream progress without flooding the Actions log with watcher events.
        tail = deque(maxlen=100)
        passed = None
        running_workload = False
        full_scans = 0
        with subprocess.Popen(command, cwd=consumer, stdout=subprocess.PIPE,
                              stderr=subprocess.STDOUT, text=True, errors="replace",
                              env={**os.environ, "FLASHGREP_LOG_FULL_SCANS": "1"}) as test:
            for line in test.stdout:
                tail.append(line)
                if line.startswith("SOAK indexed "):
                    running_workload = True
                elif line.startswith("SOAK workload complete"):
                    running_workload = False
                elif running_workload and line.startswith("flashgrep[workspace-scan]") and (
                    "scopes=None " in line or " files=200000 " in line
                ):
                    full_scans += 1
                if line.startswith(("SOAK ", "   Compiling ", "test result:", "flashgrep[workspace-scan]")) or "panicked at" in line:
                    print(line, end="", flush=True)
                if line.startswith("SOAK passed "):
                    passed = line.strip()
            if test.wait() or not passed:
                raise SystemExit("".join(tail))
        if full_scans:
            raise SystemExit(f"{full_scans} full workspace scans during callback-driven edits")
        if summary := os.getenv("GITHUB_STEP_SUMMARY"):
            with open(summary, "a", encoding="utf-8") as report:
                print(passed, file=report)
    else:
        subprocess.run(command, cwd=consumer, check=True)
