"""Exercise extractor fault handling using spool test cases."""
import argparse
import filecmp
import json
from pathlib import Path
import subprocess
import time

parser = argparse.ArgumentParser(
    description="Verify baseline restore and fault rejections against a case directory."
)
parser.add_argument("repo", type=Path)
parser.add_argument("root", type=Path)
parser.add_argument("--bin-dir", type=Path, default=None)
parser.add_argument("--verify-key", type=Path, default=None)
opts = parser.parse_args()

repo = opts.repo.resolve()
root = opts.root.resolve()
binary = opts.bin_dir.resolve() if opts.bin_dir else repo / "target/release"
public = opts.verify_key.resolve() if opts.verify_key else repo / "tests/vectors/keys/test_nopass.pub"

rejected = {"missing-content", "damaged-header", "bad-signature", "conflicting-replay"}
results = {}
for case in sorted(p for p in root.iterdir() if p.is_dir()):
    socket = root / (case.name + ".sock")
    output = root / (case.name + ".pax")
    with (root / (case.name + ".log")).open("w") as log:
        extractor = subprocess.Popen(
            [
                str(binary / "neotape-extractor"),
                "--listen",
                "unix://" + str(socket),
                "-o",
                str(output),
                "--verify-key",
                str(public),
                "--require-signed",
            ],
            stdout=log,
            stderr=log,
        )
        try:
            deadline = time.monotonic() + 10
            while not socket.exists():
                if extractor.poll() is not None or time.monotonic() > deadline:
                    raise RuntimeError("extractor did not listen")
                time.sleep(0.02)
            reader = subprocess.run(
                [
                    str(binary / "neotape-read"),
                    "--spool",
                    str(case),
                    "--connect",
                    "unix://" + str(socket),
                ],
                stdout=log,
                stderr=log,
                timeout=60,
            )
            status = extractor.wait(timeout=60)
            if case.name in rejected:
                if status == 0:
                    raise RuntimeError(f"{case.name} unexpectedly accepted")
            else:
                if (
                    status != 0
                    or reader.returncode != 0
                    or not filecmp.cmp(root / "expected.pax", output, shallow=False)
                ):
                    raise RuntimeError(f"{case.name} restore failed")
            results[case.name] = dict(
                extractor_exit=status,
                reader_exit=reader.returncode,
                expected_rejection=case.name in rejected,
                passed=True,
            )
            print(case.name, "PASS", flush=True)
        finally:
            if extractor.poll() is None:
                extractor.terminate()
                extractor.wait(timeout=10)
    (root / "results.json").write_text(json.dumps(results, indent=2))
