"""Opt-in physical LTO tape test for --resume position checks and C99 rescue readback.

Overwrites Partition 0 of the named test tape with a small 3-slice Plan v1 archive (~20 MiB),
interrupts after ch_catalog + slice 1, verifies Linux st positioning guards (rejecting BOT
and non-EOD file 1), resumes cleanly at EOD to finish slices 2-3 + archive_end, and verifies
byte-exact restoration through BOTH Rust neotape-extractor and C99 neotape_rescue extracted
from the tape's BOT recovery bundle.

Supports both local UDS and cross-host SSH + TCP (--tape-host / --listen-host).
"""
import argparse
import hashlib
import os
from pathlib import Path
import shlex
import socket
import subprocess
import sys
import tempfile
import time


def pick_free_tcp_port(bind_host):
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        s.bind((bind_host, 0))
        return s.getsockname()[1]


def wait_endpoint(uri, proc, probe_host="127.0.0.1"):
    deadline = time.monotonic() + 20
    while True:
        if proc.poll() is not None:
            raise RuntimeError(f"server exited early ({proc.returncode}): {proc.args}")
        if uri.startswith("unix://"):
            if Path(uri[7:]).exists():
                return
        else:
            _, p = uri[6:].rsplit(":", 1)
            try:
                with socket.create_connection((probe_host, int(p)), timeout=0.2):
                    return
            except OSError:
                pass
        if time.monotonic() > deadline:
            raise RuntimeError(f"endpoint timeout: {uri}")
        time.sleep(0.05)


def make_deterministic_file(path, size, seed):
    h = hashlib.blake2b(digest_size=64)
    h.update(seed.encode())
    chunk = bytearray()
    with path.open("wb") as f:
        remaining = size
        counter = 0
        while remaining > 0:
            h2 = hashlib.blake2b(digest_size=64)
            h2.update(seed.encode())
            h2.update(counter.to_bytes(8, "little"))
            block = h2.digest() * 1024  # 64 KiB
            take = min(remaining, len(block))
            f.write(block[:take])
            remaining -= take
            counter += 1
    _ = chunk


def parse_args():
    p = argparse.ArgumentParser(description="Opt-in physical tape --resume & C99 rescue smoke test.")
    p.add_argument("--device", required=True)
    p.add_argument("--repo", type=Path, required=True)
    p.add_argument("--bin-dir", type=Path, default=None)
    p.add_argument("--tape-host", default=None)
    p.add_argument("--tape-bin-dir", default=None)
    p.add_argument("--listen-host", default=None)
    p.add_argument("--connect-host", default=None)
    p.add_argument("--base-port", type=int, default=0)
    return p.parse_args()


def main():
    opts = parse_args()
    repo = opts.repo.resolve()
    local_bins = opts.bin_dir.resolve() if opts.bin_dir else repo / "target/release"
    secret = repo / "tests/vectors/keys/test_nopass.sec"
    public = repo / "tests/vectors/keys/test_nopass.pub"
    remote = opts.tape_host is not None
    if remote and not opts.listen_host:
        raise RuntimeError("--listen-host is required when --tape-host is set")
    connect_host = (opts.connect_host or opts.listen_host) if remote else None
    probe_host = "127.0.0.1" if (not remote or opts.listen_host in ("0.0.0.0", "::")) else opts.listen_host
    remote_bins = (opts.tape_bin_dir or "$HOME/vcs/NeoTape/target/release") if remote else str(local_bins)
    remote_stage = f"/tmp/neotape-resume-test-{os.getpid()}" if remote else None

    def run_tape(args, check=True):
        if remote:
            cmd_str = " ".join(
                a if str(a).startswith("$HOME/") else shlex.quote(str(a)) for a in args
            )
            cmd = ["ssh", "-o", "BatchMode=yes", opts.tape_host, cmd_str]
        else:
            cmd = list(map(str, args))
        res = subprocess.run(cmd, capture_output=True, text=True, timeout=300)
        if check and res.returncode != 0:
            raise RuntimeError(f"command failed ({res.returncode}): {args}\n{res.stdout}\n{res.stderr}")
        return res

    def tape_bin(name):
        return f"{remote_bins}/{name}"

    next_port = opts.base_port

    def make_endpoint(work, name):
        nonlocal next_port
        if remote:
            if opts.base_port > 0:
                port = next_port
                next_port += 1
            else:
                port = pick_free_tcp_port(opts.listen_host)
            return f"tcp://{opts.listen_host}:{port}", f"tcp://{connect_host}:{port}"
        uri = f"unix://{work / (name + '.sock')}"
        return uri, uri

    with tempfile.TemporaryDirectory(prefix="neotape-resume-hw-") as td:
        work = Path(td)
        src = work / "src"
        src.mkdir()
        # 3 files x 6 MiB -> 3 distinct slices with --slice-size 6M.
        make_deterministic_file(src / "s1.bin", 6 * 1024 * 1024, "slice-1")
        make_deterministic_file(src / "s2.bin", 6 * 1024 * 1024, "slice-2")
        make_deterministic_file(src / "s3.bin", 6 * 1024 * 1024, "slice-3")

        plan_path = work / "resume.plan"
        subprocess.run(
            [
                str(local_bins / "neotape-plan"),
                "-C",
                str(src),
                "--archive-name",
                "lto5-resume-smoke",
                "--slice-size",
                "6M",
                "--hash",
                "-o",
                str(plan_path),
                ".",
            ],
            check=True,
        )
        bot_tar = work / "bot.tar"
        subprocess.run([str(repo / "rescue/build_bundle.sh"), str(bot_tar)], check=True)

        remote_pub = str(public)
        remote_bot = str(bot_tar)
        try:
            st = run_tape(["mt", "-f", opts.device, "status"]).stdout
            if "partition=0" not in st or "ONLINE" not in st:
                raise RuntimeError(f"expected online tape at Partition 0:\n{st}")

            if remote:
                run_tape(["mkdir", "-p", remote_stage])
                remote_pub = f"{remote_stage}/test_nopass.pub"
                remote_bot = f"{remote_stage}/bot.tar"
                subprocess.run(
                    ["scp", "-q", str(public), str(bot_tar), f"{opts.tape_host}:{remote_stage}/"],
                    check=True,
                    timeout=60,
                )

            run_tape(["mt", "-f", opts.device, "compression", "0"])

            # 1. Start archive with --resume-file and cap volume 1 at 10 MiB (fits BOT + catalog + slice 1).
            resume_file = work / "test.resume"
            listen1, connect1 = make_endpoint(work, "arch1")
            arch1 = subprocess.Popen(
                [
                    str(local_bins / "neotape-archiver"),
                    "--listen",
                    listen1,
                    "--plan",
                    str(plan_path),
                    "--resume-file",
                    str(resume_file),
                    "--block-size",
                    "1M",
                    "--sign-key",
                    str(secret),
                ],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                wait_endpoint(listen1, arch1, probe_host)
                w1 = run_tape(
                    [
                        tape_bin("neotape-write"),
                        "--connect",
                        connect1,
                        "--tape",
                        opts.device,
                        "--erase",
                        "--verify-key",
                        remote_pub,
                        "--recovery-bundle",
                        remote_bot,
                        "--max-volume-bytes",
                        "11M",
                    ],
                    check=False,
                )
                if w1.returncode != 3:
                    raise RuntimeError(f"expected exit 3 on capped vol1, got {w1.returncode}:\n{w1.stderr}")
                # Wait briefly so archiver finishes draining the final ACK and fsyncing test.resume.
                time.sleep(0.3)
            finally:
                arch1.terminate()
                arch1.wait(timeout=15)
            print("STEP 1 PASS: wrote BOT + catalog + slice 1 + partial slice 2 and simulated interruption", flush=True)

            # 2. Rebuild exact resume point via neotape-scan or use recorded resume_file -> start resumed archiver.
            listen2, connect2 = make_endpoint(work, "arch2")
            arch2 = subprocess.Popen(
                [
                    str(local_bins / "neotape-archiver"),
                    "--listen",
                    listen2,
                    "--plan",
                    str(plan_path),
                    "--resume-file",
                    str(resume_file),
                    "--block-size",
                    "1M",
                    "--sign-key",
                    str(secret),
                ],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                wait_endpoint(listen2, arch2, probe_host)

                # 2a. Wrong position: BOT (file 0) MUST be rejected by --resume position guard!
                run_tape(["mt", "-f", opts.device, "rewind"])
                bad_bot = run_tape(
                    [
                        tape_bin("neotape-write"),
                        "--connect",
                        connect2,
                        "--tape",
                        opts.device,
                        "--resume",
                        "--verify-key",
                        remote_pub,
                    ],
                    check=False,
                )
                if bad_bot.returncode != 1:
                    raise RuntimeError(f"expected BOT resume rejection (exit 1), got {bad_bot.returncode}")
                print("STEP 2a PASS: --resume rejected BOT position without overwriting tape", flush=True)

                # 2b. Wrong positions: file 1 (catalog) AND file 2 (slice 1, wrong preceding slice) MUST be rejected!
                for wrong_fsf, desc in ((1, "file 1 (catalog)"), (2, "file 2 (after catalog, before slice 1)")):
                    run_tape(["mt", "-f", opts.device, "rewind"])
                    run_tape(["mt", "-f", opts.device, "fsf", str(wrong_fsf)])
                    bad_mid = run_tape(
                        [
                            tape_bin("neotape-write"),
                            "--connect",
                            connect2,
                            "--tape",
                            opts.device,
                            "--resume",
                            "--verify-key",
                            remote_pub,
                        ],
                        check=False,
                    )
                    if bad_mid.returncode != 1:
                        raise RuntimeError(f"expected {desc} resume rejection (exit 1), got {bad_mid.returncode}")
                print("STEP 2b PASS: --resume rejected wrong mid-tape file boundaries (file 1 and file 2)", flush=True)

                # 2c. Correct position: advance to start of slice 2 (right after slice 1 filemark:
                #     file 0 = BOT tar, file 1 = ch_catalog, file 2 = slice 1 -> fsf 3 lands at file 3).
                #     Note: if slice 2 partially started before ENOSPC, seek right after file 2 (`fsf 3`)
                #     so the resumed slice 2 cleanly overwrites the partial slice 2 tail.
                run_tape(["mt", "-f", opts.device, "rewind"])
                run_tape(["mt", "-f", opts.device, "fsf", "3"])
                good = run_tape(
                    [
                        tape_bin("neotape-write"),
                        "--connect",
                        connect2,
                        "--tape",
                        opts.device,
                        "--resume",
                        "--verify-key",
                        remote_pub,
                    ],
                    check=False,
                )
                if good.returncode != 0:
                    raise RuntimeError(f"valid --resume failed ({good.returncode}):\n{good.stderr}")
                if arch2.wait(timeout=30) != 0:
                    raise RuntimeError(f"resumed archiver failed:\n{arch2.stderr.read()}")
                print("STEP 2c PASS: --resume verified preceding slice 1 and completed archive_end", flush=True)
            finally:
                if arch2.poll() is None:
                    arch2.terminate()
                    arch2.wait(timeout=15)

            # 3. Verify inspect, catalog, Rust extractor, AND live-compiled C99 neotape_rescue from BOT!
            run_tape(["mt", "-f", opts.device, "rewind"])
            run_tape([tape_bin("neotape-inspect"), "--tape", opts.device, "--verify-key", remote_pub, "--require-signed"])
            run_tape(["mt", "-f", opts.device, "rewind"])
            run_tape([tape_bin("neotape-catalog"), "--tape", opts.device, "--verify-key", remote_pub, "--require-signed", "--format", "summary"])

            listen_e, connect_e = make_endpoint(work, "ext")
            rust_pax = work / "rust.pax"
            ext = subprocess.Popen(
                [
                    str(local_bins / "neotape-extractor"),
                    "--listen",
                    listen_e,
                    "-o",
                    str(rust_pax),
                    "--verify-key",
                    str(public),
                    "--require-signed",
                ],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            try:
                wait_endpoint(listen_e, ext, probe_host)
                run_tape(["mt", "-f", opts.device, "rewind"])
                run_tape([tape_bin("neotape-read"), "--tape", opts.device, "--connect", connect_e])
                if ext.wait(timeout=60) != 0:
                    raise RuntimeError(f"extractor failed:\n{ext.stderr.read()}")
            finally:
                if ext.poll() is None:
                    ext.terminate()
                    ext.wait(timeout=15)

            # Extract BOT bundle from tape, compile C99 neotape_rescue, and restore straight from tape!
            run_tape(["mt", "-f", opts.device, "rewind"])
            c99_dir = f"{remote_stage}/c99" if remote else str(work / "c99")
            c99_out = f"{remote_stage}/c99.pax" if remote else str(work / "c99.pax")
            c99_script = (
                f"rm -rf {shlex.quote(c99_dir)} && mkdir -p {shlex.quote(c99_dir)} && "
                f"tar -b 512 -xf {shlex.quote(opts.device)} -C {shlex.quote(c99_dir)} && "
                f"cd {shlex.quote(c99_dir)}/neotape-rescue && "
                "cc -O2 -std=c99 -Wall -Wextra -Werror -Iblake3 "
                "-DBLAKE3_NO_SSE2 -DBLAKE3_NO_SSE41 -DBLAKE3_NO_AVX2 "
                "-DBLAKE3_NO_AVX512 -DBLAKE3_USE_NEON=0 "
                "neotape_rescue.c blake3/blake3.c blake3/blake3_dispatch.c "
                "blake3/blake3_portable.c -o neotape_rescue && "
                f"mt -f {shlex.quote(opts.device)} rewind && "
                f"./neotape_rescue --tape {shlex.quote(opts.device)} -o {shlex.quote(c99_out)}"
            )
            if remote:
                subprocess.run(["ssh", "-o", "BatchMode=yes", opts.tape_host, c99_script], check=True, timeout=300)
                c99_pax = work / "c99.pax"
                subprocess.run(["scp", "-q", f"{opts.tape_host}:{c99_out}", str(c99_pax)], check=True, timeout=120)
            else:
                subprocess.run(["sh", "-c", c99_script], check=True, timeout=300)
                c99_pax = Path(c99_out)

            if rust_pax.read_bytes() != c99_pax.read_bytes():
                raise RuntimeError("C99 neotape_rescue output differs from Rust neotape-extractor!")

            unpacked = work / "unpacked"
            unpacked.mkdir()
            subprocess.run(
                ["bsdtar", "-xpf", str(rust_pax), "-C", str(unpacked)],
                check=True,
                env=dict(os.environ, LC_ALL="C.UTF-8"),
            )
            for name in ("s1.bin", "s2.bin", "s3.bin"):
                if (unpacked / name).read_bytes() != (src / name).read_bytes():
                    raise RuntimeError(f"restored {name} differs from source")
            print("ALL PASS: inspect, catalog, Rust extractor, C99 BOT rescue, and bsdtar match 100%", flush=True)
        finally:
            run_tape(["mt", "-f", opts.device, "compression", "1"], check=False)
            if remote and remote_stage:
                run_tape(["rm", "-rf", remote_stage], check=False)


if __name__ == "__main__":
    main()
