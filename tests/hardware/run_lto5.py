"""Explicit opt-in, destructive Partition-0 hardware regression.

Supports both local Unix-domain socket execution and cross-host SSH + TCP execution
(--tape-host / --listen-host / --connect-host), as well as single-cartridge automatic
overwrite or multi-cartridge operator-prompted volume swaps (--prompt-cartridge).

Run only on the test tape(s) named by --device. Compression is restored in finally.
The source snapshot and source.plan must already exist. No source tree is edited.
"""
import argparse
import asyncio
import csv
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import signal
import socket
import struct
import subprocess
import sys
import time


def message_header(data):
    return data[0], struct.unpack_from("<Q", data, 1)[0]


def pick_free_tcp_port(bind_host):
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        s.bind((bind_host, 0))
        return s.getsockname()[1]


async def run_proxy(listen_uri, upstream_uri, log_path, ready_path, drop_ack_seq):
    async def handle(reader, writer):
        if upstream_uri.startswith("unix://"):
            remote_reader, remote_writer = await asyncio.open_unix_connection(upstream_uri[7:])
        else:
            host_port = upstream_uri[6:]
            uh, up = host_port.rsplit(":", 1)
            remote_reader, remote_writer = await asyncio.open_connection(uh, int(up))
        with log_path.open("w", buffering=1) as log:
            async def forward(inp, out):
                while True:
                    header = await inp.readexactly(9)
                    kind, size = message_header(header)
                    if size > 16 * 1024**2:
                        raise RuntimeError("oversized wire message")
                    payload = await inp.readexactly(size)
                    if kind == 5:
                        seq = struct.unpack("<Q", payload)[0]
                        action = "drop" if seq == drop_ack_seq else "forward"
                        log.write(f"ack\t{seq}\t{action}\n")
                        if seq == drop_ack_seq:
                            continue
                    elif kind == 2:
                        # header_version = 1 offsets: global_frame_seq_num @ 192, channel_type @ 176.
                        seq = struct.unpack_from("<Q", payload, 192)[0]
                        log.write(f"frame\t{seq}\t{payload[176]}\n")
                    out.write(header + payload)
                    await out.drain()

            tasks = [
                asyncio.create_task(forward(reader, remote_writer)),
                asyncio.create_task(forward(remote_reader, writer)),
            ]
            done, pending = await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
            for task in pending:
                task.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)
        remote_writer.close()
        writer.close()

    if listen_uri.startswith("unix://"):
        server = await asyncio.start_unix_server(handle, path=listen_uri[7:])
    else:
        lh, lp = listen_uri[6:].rsplit(":", 1)
        server = await asyncio.start_server(handle, lh, int(lp))
    ready_path.write_text("ready\n")
    async with server:
        await server.serve_forever()


def wait_endpoint(uri, process, probe_host="127.0.0.1"):
    deadline = time.monotonic() + 30
    while True:
        if process.poll() is not None:
            raise RuntimeError(f"server exited before listening: {process.args}")
        if uri.startswith("unix://"):
            if Path(uri[7:]).exists():
                return
        else:
            _, port_str = uri[6:].rsplit(":", 1)
            try:
                with socket.create_connection((probe_host, int(port_str)), timeout=0.2):
                    return
            except OSError:
                pass
        if time.monotonic() > deadline:
            raise RuntimeError(f"endpoint timeout: {uri}")
        time.sleep(0.05)


def verify_tree(root):
    manifest = json.loads((root / "source-manifest.json").read_text())
    restored = root / "restored"
    expected = {item["path"] for item in manifest}
    actual = set()
    for folder, dirs, files in os.walk(restored, followlinks=False):
        for name in dirs + files:
            actual.add(str((Path(folder) / name).relative_to(restored)))
    if actual != expected:
        missing = sorted(expected - actual)[:5]
        extra = sorted(actual - expected)[:5]
        raise RuntimeError(
            f"path set mismatch: missing={len(expected - actual)} {missing} "
            f"extra={len(actual - expected)} {extra}"
        )
    for item in manifest:
        path = restored / item["path"]
        if item["kind"] == "l":
            if not path.is_symlink() or os.readlink(path) != item["target"]:
                raise RuntimeError(f"symlink mismatch: {path}")
        elif item["kind"] == "d":
            if not path.is_dir() or path.is_symlink():
                raise RuntimeError(f"directory mismatch: {path}")
        else:
            if not path.is_file() or path.is_symlink() or path.stat().st_size != item["size"]:
                raise RuntimeError(f"file type/size mismatch: {path}")
            with path.open("rb") as stream:
                digest = hashlib.file_digest(stream, "sha256").hexdigest()
            if digest != item["sha256"]:
                raise RuntimeError(f"source digest mismatch: {path}")
            if path.stat().st_mode & 0o7777 != item["mode"]:
                raise RuntimeError(f"file mode mismatch: {path}")
    return len(manifest)


def prompt_next_cartridge(volume, device, tape_host):
    where = f"{tape_host}:{device}" if tape_host else device
    prompt = (
        f"\n>>> Load blank formatted test cartridge #{volume} into {where} and press Enter "
        f"(or type 'q' to abort): "
    )
    if sys.stdin.isatty():
        answer = input(prompt)
    else:
        with open("/dev/tty", "r+", encoding="utf-8") as tty:
            tty.write(prompt)
            tty.flush()
            answer = tty.readline()
    if answer.strip().lower().startswith("q"):
        raise RuntimeError("operator aborted cartridge swap")


def parse_args():
    parser = argparse.ArgumentParser(
        description="Opt-in Partition-0 LTO-5 hardware regression (local UDS or cross-host SSH+TCP)."
    )
    parser.add_argument("--device", required=True, help="Tape device path on tape host (e.g. /dev/nst0).")
    parser.add_argument("--root", type=Path, required=True, help="Local run directory from prepare_source.py.")
    parser.add_argument("--repo", type=Path, required=True, help="Local NeoTape repository root.")
    parser.add_argument("--bin-dir", type=Path, default=None, help="Local binaries dir (default repo/target/release).")
    parser.add_argument("--tape-host", default=None, help="Optional SSH host owning --device (enables TCP mode).")
    parser.add_argument(
        "--tape-bin-dir",
        default=None,
        help="Remote binaries dir on --tape-host (default ~/vcs/NeoTape/target/release).",
    )
    parser.add_argument(
        "--listen-host",
        default=None,
        help="Local TCP bind IP/host when --tape-host is set (e.g. LAN IP).",
    )
    parser.add_argument(
        "--connect-host",
        default=None,
        help="TCP IP/host used by --tape-host to reach local servers (defaults to --listen-host).",
    )
    parser.add_argument(
        "--base-port",
        type=int,
        default=0,
        help="Optional fixed base TCP port (uses N, N+1, N+2 for archiver/extractor/proxy; 0 = ephemeral).",
    )
    parser.add_argument("--block-size", default="1M", help="NeoTape block size (default 1M).")
    parser.add_argument("--v1-max-bytes", default="257M", help="Volume 1 software capacity limit (default 257M).")
    parser.add_argument(
        "--drop-ack-seq",
        type=int,
        default=255,
        help="1-based global_frame_seq_num ACK withheld on volume 1 (default 255; 0 disables drop).",
    )
    parser.add_argument("--max-volumes", type=int, default=8, help="Safety cap on volume count (default 8).")
    parser.add_argument(
        "--prompt-cartridge",
        action="store_true",
        help="Prompt operator to swap cartridges between volumes instead of overwriting one tape.",
    )
    parser.add_argument(
        "--eject",
        action="store_true",
        help="With --prompt-cartridge, run 'mt offline' before prompting for the next cartridge.",
    )
    parser.add_argument(
        "--skip-bot-rescue-compile",
        action="store_true",
        help="Skip extracting recovery.tar from tape and compiling C99 neotape_rescue on volume 1.",
    )
    parser.add_argument(
        "--archive-name",
        default="lto5-hardware-v1",
        help="Archive name (must match source.plan /archive_name/ if present).",
    )
    # Internal subprocess proxy entry point.
    parser.add_argument("--proxy", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--proxy-listen", default=None, help=argparse.SUPPRESS)
    parser.add_argument("--proxy-upstream", default=None, help=argparse.SUPPRESS)
    return parser.parse_args()


def main():
    opts = parse_args()
    root = opts.root.resolve()
    repo = opts.repo.resolve()

    if opts.proxy:
        asyncio.run(
            run_proxy(
                opts.proxy_listen,
                opts.proxy_upstream,
                root / "v1-wire.tsv",
                root / "proxy.ready",
                opts.drop_ack_seq,
            )
        )
        return

    local_bins = opts.bin_dir.resolve() if opts.bin_dir else repo / "target/release"
    secret = repo / "tests/vectors/keys/test_nopass.sec"
    public = repo / "tests/vectors/keys/test_nopass.pub"

    remote = opts.tape_host is not None
    if remote:
        if not opts.listen_host:
            raise RuntimeError("--listen-host is required when --tape-host is set")
        connect_host = opts.connect_host or opts.listen_host
        probe_host = "127.0.0.1" if opts.listen_host in ("0.0.0.0", "::") else opts.listen_host
        remote_bins = opts.tape_bin_dir or "$HOME/vcs/NeoTape/target/release"
        remote_stage = f"/tmp/neotape-hw-{os.getpid()}"
        if opts.base_port > 0:
            archiver_port = opts.base_port
            extractor_port = opts.base_port + 1
            proxy_port = opts.base_port + 2
        else:
            archiver_port = pick_free_tcp_port(opts.listen_host)
            extractor_port = pick_free_tcp_port(opts.listen_host)
            proxy_port = pick_free_tcp_port(opts.listen_host)
        archiver_listen = f"tcp://{opts.listen_host}:{archiver_port}"
        archiver_upstream = f"tcp://{probe_host}:{archiver_port}"
        archiver_connect = f"tcp://{connect_host}:{archiver_port}"
        proxy_listen = f"tcp://{opts.listen_host}:{proxy_port}"
        proxy_connect = f"tcp://{connect_host}:{proxy_port}"
        extractor_listen = f"tcp://{opts.listen_host}:{extractor_port}"
        extractor_connect = f"tcp://{connect_host}:{extractor_port}"
    else:
        probe_host = "127.0.0.1"
        remote_bins = str(local_bins)
        remote_stage = None
        archiver_listen = f"unix://{root / 'archiver.sock'}"
        archiver_upstream = archiver_listen
        archiver_connect = archiver_listen
        proxy_listen = f"unix://{root / 'proxy.sock'}"
        proxy_connect = proxy_listen
        extractor_listen = f"unix://{root / 'extractor.sock'}"
        extractor_connect = extractor_listen

    children = []
    logs = []
    results = {
        "mode": "ssh-tcp" if remote else "local-uds",
        "multi_cartridge": opts.prompt_cartridge,
        "drop_ack_seq": opts.drop_ack_seq,
        "block_size": opts.block_size,
    }

    def run_local(label, arguments, accepted=(0,), timeout=3600, env=None):
        print(f"START {label}", flush=True)
        begin = time.monotonic()
        with (root / f"{label}.log").open("w") as log:
            res = subprocess.run(
                list(map(str, arguments)),
                stdout=log,
                stderr=subprocess.STDOUT,
                timeout=timeout,
                env=env,
            )
        results[label] = dict(exit=res.returncode, seconds=round(time.monotonic() - begin, 2))
        (root / "results.json").write_text(json.dumps(results, indent=2))
        print(f"END {label}: {results[label]}", flush=True)
        if res.returncode not in accepted:
            raise RuntimeError(f"{label} failed (exit={res.returncode}); see {label}.log")
        return res.returncode

    def tape_cmd(arguments):
        if not remote:
            return list(map(str, arguments))
        shell_cmd = " ".join(
            arg if arg.startswith("$HOME/") else shlex.quote(str(arg))
            for arg in arguments
        )
        return ["ssh", "-o", "BatchMode=yes", opts.tape_host, shell_cmd]

    def run_tape(label, arguments, accepted=(0,), timeout=3600):
        return run_local(label, tape_cmd(arguments), accepted=accepted, timeout=timeout)

    def tape_bin(name):
        return f"{remote_bins}/{name}"

    def run_tape_output(label, arguments, timeout=60):
        run_tape(label, arguments, timeout=timeout)
        return (root / f"{label}.log").read_text()

    def force_fixed_block():
        run_tape("setblk-512", ["mt", "-f", opts.device, "setblk", "512"], timeout=60)

    def require_variable_block(status, who):
        if "Tape block size 0 bytes" not in status:
            raise RuntimeError(f"{who} did not restore variable block mode:\n{status}")

    def require_partition0_online(status, expect_bot=False):
        if "partition=0" not in status or "ONLINE" not in status:
            raise RuntimeError(f"expected online test tape at Partition 0:\n{status}")
        if expect_bot and "BOT" not in status:
            raise RuntimeError(f"expected tape at BOT before writing new cartridge:\n{status}")

    def start_server(label, arguments):
        log = (root / f"{label}.log").open("w")
        logs.append(log)
        proc = subprocess.Popen(list(map(str, arguments)), stdout=log, stderr=log)
        children.append(proc)
        return proc

    def interrupted(signum, _frame):
        raise RuntimeError(f"interrupted by signal {signum}")

    signal.signal(signal.SIGTERM, interrupted)
    signal.signal(signal.SIGINT, interrupted)

    remote_public = str(public)
    remote_recovery = str(root / "recovery.tar")

    try:
        if remote:
            run_tape("remote-stage-mkdir", ["mkdir", "-p", remote_stage], timeout=30)
            remote_public = f"{remote_stage}/test_nopass.pub"
            remote_recovery = f"{remote_stage}/recovery.tar"
            run_local(
                "remote-stage-copy",
                ["scp", "-q", str(public), str(root / "recovery.tar"), f"{opts.tape_host}:{remote_stage}/"],
                timeout=120,
            )

        status = run_tape_output("initial-status", ["mt", "-f", opts.device, "status"])
        require_partition0_online(status, expect_bot=opts.prompt_cartridge)
        run_tape("compression-off", ["mt", "-f", opts.device, "compression", "0"], timeout=60)

        archiver = start_server(
            "archiver",
            [
                local_bins / "neotape-archiver",
                "--listen",
                archiver_listen,
                "--plan",
                root / "source.plan",
                "--block-size",
                opts.block_size,
                "--sign-key",
                secret,
                "--replay-window",
                "64",
                "--output-buffer-size",
                "256M",
                "--io-threads",
                "8",
                "--archive-name",
                opts.archive_name,
                "--debug",
            ],
        )
        wait_endpoint(archiver_listen, archiver, probe_host)

        extractor = start_server(
            "extractor",
            [
                local_bins / "neotape-extractor",
                "--listen",
                extractor_listen,
                "-o",
                root / "restored.pax",
                "--catalog-output",
                root / "restored.plan",
                "--verify-key",
                public,
                "--require-signed",
            ],
        )
        wait_endpoint(extractor_listen, extractor, probe_host)

        proxy_proc = start_server(
            "proxy",
            [
                sys.executable,
                __file__,
                "--proxy",
                "--device",
                opts.device,
                "--root",
                root,
                "--repo",
                repo,
                "--drop-ack-seq",
                str(opts.drop_ack_seq),
                "--proxy-listen",
                proxy_listen,
                "--proxy-upstream",
                archiver_upstream,
            ],
        )
        wait_endpoint(proxy_listen, proxy_proc, probe_host)

        volume, code = 0, 3
        while code == 3:
            volume += 1
            if volume > opts.max_volumes:
                raise RuntimeError(f"archive did not finish within {opts.max_volumes} volumes")
            if volume > 1 and opts.prompt_cartridge:
                if opts.eject:
                    run_tape(f"v{volume - 1}-eject", ["mt", "-f", opts.device, "offline"], timeout=600)
                prompt_next_cartridge(volume, opts.device, opts.tape_host)
                swap_status = run_tape_output(f"v{volume}-initial-status", ["mt", "-f", opts.device, "status"])
                require_partition0_online(swap_status, expect_bot=True)
                run_tape(f"v{volume}-compression-off", ["mt", "-f", opts.device, "compression", "0"], timeout=60)

            endpoint = proxy_connect if (volume == 1 and opts.drop_ack_seq > 0) else archiver_connect
            write_opts = [
                tape_bin("neotape-write"),
                "--connect",
                endpoint,
                "--tape",
                opts.device,
                "--erase",
                "--verify-key",
                remote_public,
                "--output-buffer-size",
                "256M",
                "--debug",
            ]
            if volume == 1:
                write_opts += [
                    "--recovery-bundle",
                    remote_recovery,
                    "--max-volume-bytes",
                    opts.v1_max_bytes,
                ]
                force_fixed_block()

            code = run_tape(f"v{volume}-write", write_opts, accepted=(0, 3))
            status = run_tape_output(f"v{volume}-after-write-status", ["mt", "-f", opts.device, "status"])
            if volume == 1:
                require_variable_block(status, "writer")
                force_fixed_block()

            run_tape(f"v{volume}-rewind-read", ["mt", "-f", opts.device, "rewind"], timeout=600)
            run_tape(
                f"v{volume}-read",
                [
                    tape_bin("neotape-read"),
                    "--tape",
                    opts.device,
                    "--connect",
                    extractor_connect,
                    "--debug",
                ],
            )
            status = run_tape_output(f"v{volume}-after-read-status", ["mt", "-f", opts.device, "status"])
            if volume == 1:
                require_variable_block(status, "reader")
                if opts.drop_ack_seq > 0:
                    acks = [
                        int(row[1])
                        for row in csv.reader((root / "v1-wire.tsv").open(), delimiter="\t")
                        if row and row[0] == "ack"
                    ]
                    read_log = (root / "v1-read.log").read_text()
                    read_seqs = [int(m.group(1)) for m in re.finditer(r"acked global_seq=(\d+)", read_log)]
                    if acks != read_seqs or opts.drop_ack_seq not in acks:
                        raise RuntimeError("V1 ACK/readback mismatch or lost-ACK injection not reached")
                    print(
                        f"V1 CHECKPOINT: {len(read_seqs)} committed records read back, "
                        f"ACK {opts.drop_ack_seq} withheld",
                        flush=True,
                    )

            if volume == 1 or code == 0:
                run_tape(f"v{volume}-rewind-inspect", ["mt", "-f", opts.device, "rewind"], timeout=600)
                run_tape(
                    f"v{volume}-inspect",
                    [
                        tape_bin("neotape-inspect"),
                        "--tape",
                        opts.device,
                        "--verify-key",
                        remote_public,
                        "--require-signed",
                    ],
                )
                run_tape(f"v{volume}-rewind-scan", ["mt", "-f", opts.device, "rewind"], timeout=600)
                run_tape(
                    f"v{volume}-scan",
                    [tape_bin("neotape-scan"), "--tape", opts.device, "-v"],
                )

            if volume == 1:
                run_tape("v1-rewind-catalog", ["mt", "-f", opts.device, "rewind"], timeout=600)
                run_tape(
                    "v1-catalog",
                    [
                        tape_bin("neotape-catalog"),
                        "--tape",
                        opts.device,
                        "--verify-key",
                        remote_public,
                        "--require-signed",
                        "--format",
                        "summary",
                    ],
                )
                if not opts.skip_bot_rescue_compile:
                    run_tape("v1-rewind-bot-rescue", ["mt", "-f", opts.device, "rewind"], timeout=600)
                    bot_work = f"{remote_stage}/bot-extract" if remote else str(root / "bot-extract")
                    compile_cmd = (
                        f"rm -rf {shlex.quote(bot_work)} && mkdir -p {shlex.quote(bot_work)} && "
                        f"tar -b 512 -xf {shlex.quote(opts.device)} -C {shlex.quote(bot_work)} && "
                        f"cd {shlex.quote(bot_work)}/neotape-rescue && "
                        "cc -O2 -std=c99 -Wall -Wextra -Werror -Iblake3 "
                        "-DBLAKE3_NO_SSE2 -DBLAKE3_NO_SSE41 -DBLAKE3_NO_AVX2 "
                        "-DBLAKE3_NO_AVX512 -DBLAKE3_USE_NEON=0 "
                        "neotape_rescue.c blake3/blake3.c blake3/blake3_dispatch.c "
                        "blake3/blake3_portable.c -o neotape_rescue && "
                        "./neotape_rescue --help"
                    )
                    if remote:
                        run_local("v1-bot-rescue-compile", ["ssh", "-o", "BatchMode=yes", opts.tape_host, compile_cmd], timeout=600)
                    else:
                        run_local("v1-bot-rescue-compile", ["sh", "-c", compile_cmd], timeout=600)

        results["volumes"] = volume
        if archiver.wait(timeout=120) != 0 or extractor.wait(timeout=120) != 0:
            raise RuntimeError("archiver or extractor exited non-zero")
        ext_text = (root / "extractor.log").read_text()
        if opts.drop_ack_seq > 0 and f"suppressed replay global_seq={opts.drop_ack_seq}" not in ext_text:
            raise RuntimeError(f"expected lost-ACK retry at global_seq={opts.drop_ack_seq} was not suppressed")
        if (root / "restored.plan").read_bytes() != (root / "source.plan").read_bytes():
            raise RuntimeError("restored ch_catalog does not match source.plan byte-for-byte")
        results["catalog_verified"] = True

        restored = root / "restored"
        restored.mkdir()
        unpack_env = dict(os.environ, LC_ALL="C.UTF-8")
        run_local("unpack", ["bsdtar", "-xpf", root / "restored.pax", "-C", restored], env=unpack_env)
        print("START compare-to-source-manifest", flush=True)
        results["source_comparison"] = dict(entries=verify_tree(root), passed=True)
        (root / "results.json").write_text(json.dumps(results, indent=2))
        print("SOURCE COMPARISON PASSED", flush=True)
    finally:
        for child in reversed(children):
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait(timeout=15)
        for log in logs:
            log.close()
        try:
            run_tape("compression-on", ["mt", "-f", opts.device, "compression", "1"], timeout=60)
        except Exception as err:
            print(f"warning: failed to restore compression: {err}", file=sys.stderr)
        if remote and remote_stage:
            try:
                run_tape("remote-stage-cleanup", ["rm", "-rf", remote_stage], timeout=30)
            except Exception as err:
                print(f"warning: failed to clean remote stage: {err}", file=sys.stderr)


if __name__ == "__main__":
    main()
