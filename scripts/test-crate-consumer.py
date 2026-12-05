"""Run the public Rust API tests with the packaged crate as a downstream dependency."""

import json
from pathlib import Path
import shutil
import subprocess
import tempfile

root = Path(__file__).resolve().parents[1]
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
    for name in ["repository.rs", "embedded.rs"]:
        shutil.copy(root / "tests" / name, consumer / "tests" / name)
    shutil.copy(root / "Cargo.lock", consumer / "Cargo.lock")
    subprocess.run(["cargo", "test", "--offline", "--target-dir", target_dir], cwd=consumer, check=True)
