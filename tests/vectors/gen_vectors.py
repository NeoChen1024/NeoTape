#!/usr/bin/env python3
"""Independent reference vector generator for NeoTape v1 and PAX Encoding Profile.

Uses system `b3sum` for BLAKE3 digests, bundled `3rdparty/signify` (built out-of-tree)
for OpenBSD signify Ed25519 signatures, and `struct.pack` for exact 512-byte Frame
Header serialization. Never invokes Rust code under test.
"""

from __future__ import annotations

import argparse
import base64
import json
import os
import pathlib
import shutil
import struct
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[2]
VECTORS_DIR = ROOT / "tests" / "vectors"
KEYS_DIR = VECTORS_DIR / "keys"
GOLDEN_DIR = VECTORS_DIR / "golden"

MAGIC = b"NeoTape\x00"
HEADER_VERSION = 1
PAYLOAD_RAW = 1
PAYLOAD_PAX = 2
CH_CONTENT = 1
CH_CATALOG = 2
CH_ARCHIVE_END = 255
FLAG_END = 1 << 0
FLAG_SIGNED = 1 << 1
FLAG_SIDEBAND = 1 << 2
CREATED_UTC_UNSPECIFIED = -(1 << 63)


def b3sum_raw(data: bytes) -> bytes:
    proc = subprocess.run(
        ["b3sum", "--raw", "-"],
        input=data,
        capture_output=True,
        check=True,
    )
    assert len(proc.stdout) == 32
    return proc.stdout


def load_signify_pub(path: pathlib.Path) -> tuple[bytes, bytes]:
    lines = path.read_text(encoding="utf-8").splitlines()
    assert len(lines) == 2 and lines[0].startswith("untrusted comment: ")
    blob = base64.b64decode(lines[1])
    assert len(blob) == 42 and blob[:2] == b"Ed"
    return blob[2:10], blob[10:42]


def signify_sign_raw(signify_bin: pathlib.Path, sec_path: pathlib.Path, message: bytes) -> bytes:
    """Return 72 bytes: 8-byte key_id || 64-byte Ed25519 signature via 3rdparty/signify."""
    with tempfile.TemporaryDirectory() as td:
        msg_path = pathlib.Path(td) / "msg.bin"
        sig_path = pathlib.Path(td) / "msg.sig"
        msg_path.write_bytes(message)
        subprocess.run(
            [str(signify_bin), "-S", "-s", str(sec_path), "-m", str(msg_path), "-x", str(sig_path)],
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )
        lines = sig_path.read_text(encoding="utf-8").splitlines()
        assert len(lines) == 2 and lines[0].startswith("untrusted comment: ")
        blob = base64.b64decode(lines[1])
        assert len(blob) == 74 and blob[:2] == b"Ed"
        return blob[2:74]


def encode_archive_name(name: str) -> bytes:
    raw = name.encode("utf-8")
    assert len(raw) <= 63 and b"\x00" not in raw
    return raw + b"\x00" * (64 - len(raw))


def derive_archive_uid(
    payload_kind: int,
    block_size_kib: int,
    archive_name: str,
    base_archive_uid: bytes,
    created_utc: int,
    salt: bytes,
) -> bytes:
    assert len(base_archive_uid) == 32
    preimage = (
        b"NeoTape-uid\x00"
        + struct.pack("<BH", payload_kind, block_size_kib)
        + encode_archive_name(archive_name)
        + base_archive_uid
        + struct.pack("<qQ", created_utc, len(salt))
        + salt
    )
    return b3sum_raw(preimage)


def compute_logical_and_frame_hash(record: bytes) -> tuple[bytes, bytes]:
    assert len(record) >= 512
    volume_seq_num = record[160:168]
    logical_image = record[:160] + (b"\x00" * 8) + record[168:408] + (b"\x00" * 104) + record[512:]
    logical_hash = b3sum_raw(logical_image)
    frame_hash = b3sum_raw(b"NeoTape-vol\x00" + volume_seq_num + logical_hash)
    return logical_hash, frame_hash


def chain_archive_digest(logical_hashes: list[bytes]) -> bytes:
    chain = b"\x00" * 32
    for lh in logical_hashes:
        assert len(lh) == 32
        chain = b3sum_raw(b"NeoTape-chain\x00" + chain + lh)
    return chain


def build_frame(
    *,
    payload_kind: int,
    block_size_kib: int,
    archive_name: str,
    archive_uid: bytes,
    base_archive_uid: bytes,
    created_utc: int,
    volume_seq_num: int,
    slice_seq_num: int,
    channel_type: int,
    flags: int,
    global_frame_seq_num: int,
    channel_frame_seq_num: int,
    payload: bytes,
    sideband: bytes = b"\x00" * 128,
    signify_bin: pathlib.Path | None = None,
    sec_key: pathlib.Path | None = None,
) -> tuple[bytes, bytes, bytes]:
    rec_size = block_size_kib * 1024
    assert len(payload) <= rec_size - 512
    assert len(archive_uid) == 32 and len(base_archive_uid) == 32 and len(sideband) == 128

    header = bytearray(512)
    header[0:8] = MAGIC
    header[8] = HEADER_VERSION
    header[9] = payload_kind
    struct.pack_into("<H", header, 10, block_size_kib)
    # 12..16 _archive_reserved0 = 0
    header[16:80] = encode_archive_name(archive_name)
    header[80:112] = archive_uid
    header[112:144] = base_archive_uid
    struct.pack_into("<q", header, 144, created_utc)
    # 152..160 _archive_reserved1 = 0
    struct.pack_into("<QQ", header, 160, volume_seq_num, slice_seq_num)
    header[176] = channel_type
    # 177..180 _frame_reserved0 = 0
    struct.pack_into("<IQQQ", header, 180, len(payload), flags, global_frame_seq_num, channel_frame_seq_num)
    # 208..280 _reserved = 0
    header[280:408] = sideband

    rec = bytearray(bytes(header) + payload + b"\x00" * (rec_size - 512 - len(payload)))
    logical_hash, frame_hash = compute_logical_and_frame_hash(bytes(rec))
    if flags & FLAG_SIGNED:
        assert signify_bin is not None and sec_key is not None
        sig = signify_sign_raw(signify_bin, sec_key, b"NeoTape-frame\x00" + frame_hash)
        rec[408:480] = sig
    rec[480:512] = frame_hash
    return bytes(rec), logical_hash, frame_hash


def rehash_record(rec: bytearray) -> bytes:
    """Recompute frame_hash for a mutated record (leaving signature untouched)."""
    _, fh = compute_logical_and_frame_hash(bytes(rec))
    rec[480:512] = fh
    return bytes(rec)


# ---------------------------------------------------------------------------
# Independent NeoTape PAX Encoding Profile implementation (09-plan-metadata.md)
# ---------------------------------------------------------------------------


def is_ustar_ascii(b: bytes) -> bool:
    return all(1 <= x <= 0x7F for x in b)


def is_valid_utf8(b: bytes) -> bool:
    try:
        b.decode("utf-8")
        return True
    except UnicodeDecodeError:
        return False


def split_ustar_path(path: bytes) -> tuple[bytes, bytes, bool]:
    if is_ustar_ascii(path):
        if len(path) <= 100:
            return b"", path, False
        # Largest slash index i with 1 <= i <= 155 and 1 <= len - i - 1 <= 100
        for i in range(min(155, len(path) - 2), 0, -1):
            if path[i] == 0x2F and 1 <= len(path) - i - 1 <= 100:
                return path[:i], path[i + 1 :], False
    return b"", path[:100], True


def format_pax_mtime(sec: int, nsec: int) -> bytes:
    assert 0 <= nsec <= 999_999_999
    if nsec == 0:
        return str(sec).encode("ascii")
    if sec >= 0:
        frac = f"{nsec:09d}".rstrip("0")
        return f"{sec}.{frac}".encode("ascii")
    abs_sec = -(sec + 1)
    frac = f"{1_000_000_000 - nsec:09d}".rstrip("0")
    return f"-{abs_sec}.{frac}".encode("ascii")


def encode_pax_record(key: bytes, value: bytes) -> bytes:
    tail = b" " + key + b"=" + value + b"\n"
    digits = 1
    while True:
        total = digits + len(tail)
        rendered = str(total).encode("ascii")
        if len(rendered) == digits:
            return rendered + tail
        digits = len(rendered)


def build_ustar_block(
    *,
    name: bytes,
    mode: int,
    uid: int,
    gid: int,
    size: int,
    mtime_oct: int,
    typeflag: bytes,
    linkname: bytes = b"",
    uname: bytes = b"",
    gname: bytes = b"",
    devmajor: int | None = None,
    devminor: int | None = None,
    prefix: bytes = b"",
) -> bytes:
    blk = bytearray(512)
    blk[0 : len(name)] = name
    blk[100:108] = f"{mode & 0o7777:07o}\x00".encode("ascii")
    blk[108:116] = f"{uid:07o}\x00".encode("ascii")
    blk[116:124] = f"{gid:07o}\x00".encode("ascii")
    blk[124:136] = f"{size:011o}\x00".encode("ascii")
    blk[136:148] = f"{mtime_oct:011o}\x00".encode("ascii")
    blk[148:156] = b"        "
    blk[156:157] = typeflag
    blk[157 : 157 + len(linkname)] = linkname
    blk[257:263] = b"ustar\x00"
    blk[263:265] = b"00"
    blk[265 : 265 + len(uname)] = uname
    blk[297 : 297 + len(gname)] = gname
    if devmajor is not None:
        blk[329:337] = f"{devmajor:07o}\x00".encode("ascii")
    if devminor is not None:
        blk[337:345] = f"{devminor:07o}\x00".encode("ascii")
    blk[345 : 345 + len(prefix)] = prefix
    chksum = sum(blk)
    blk[148:156] = f"{chksum:06o}\x00 ".encode("ascii")
    return bytes(blk)


def encode_pax_entry_header(
    *,
    path: bytes,
    kind: str,
    mode: int,
    size: int = 0,
    mtime: tuple[int, int] | None = None,
    uid: int | None = None,
    uname: bytes = b"",
    gid: int | None = None,
    gname: bytes = b"",
    link_target: bytes = b"",
    rdev: tuple[int, int] | None = None,
) -> bytes:
    typeflag_map = {"f": b"0", "h": b"1", "l": b"2", "c": b"3", "b": b"4", "d": b"5", "p": b"6"}
    typeflag = typeflag_map[kind]

    pax_kvs: dict[bytes, bytes] = {}
    prefix, ustar_name, need_pax_path = split_ustar_path(path)
    if need_pax_path:
        pax_kvs[b"path"] = path

    ustar_link = b""
    if kind in ("h", "l"):
        if is_ustar_ascii(link_target) and len(link_target) <= 100:
            ustar_link = link_target
        else:
            ustar_link = link_target[:100]
            pax_kvs[b"linkpath"] = link_target

    ustar_uid = 0
    if uid is not None:
        if uid <= 0o7777777:
            ustar_uid = uid
        else:
            pax_kvs[b"uid"] = str(uid).encode("ascii")

    ustar_gid = 0
    if gid is not None:
        if gid <= 0o7777777:
            ustar_gid = gid
        else:
            pax_kvs[b"gid"] = str(gid).encode("ascii")

    ustar_size = 0
    if kind == "f":
        if size <= 0o77777777777:
            ustar_size = size
        else:
            pax_kvs[b"size"] = str(size).encode("ascii")

    ustar_mtime = 0
    if mtime is not None:
        sec, nsec = mtime
        if 0 <= sec <= 0o77777777777 and nsec == 0:
            ustar_mtime = sec
        else:
            if 0 <= sec <= 0o77777777777:
                ustar_mtime = sec
            pax_kvs[b"mtime"] = format_pax_mtime(sec, nsec)

    ustar_uname = b""
    if uname:
        if is_ustar_ascii(uname) and len(uname) <= 31:
            ustar_uname = uname
        else:
            ustar_uname = uname[:31]
            pax_kvs[b"uname"] = uname

    ustar_gname = b""
    if gname:
        if is_ustar_ascii(gname) and len(gname) <= 31:
            ustar_gname = gname
        else:
            ustar_gname = gname[:31]
            pax_kvs[b"gname"] = gname

    devmajor = rdev[0] if kind in ("c", "b") and rdev is not None else None
    devminor = rdev[1] if kind in ("c", "b") and rdev is not None else None

    out = bytearray()
    if pax_kvs:
        needs_binary = any(
            not is_valid_utf8(field)
            for field in (path, link_target if kind in ("h", "l") else b"", uname, gname)
        )
        if needs_binary:
            pax_kvs[b"hdrcharset"] = b"BINARY"
        ordered_keys = [
            b"hdrcharset",
            b"gid",
            b"gname",
            b"linkpath",
            b"mtime",
            b"path",
            b"size",
            b"uid",
            b"uname",
        ]
        pax_payload = b"".join(encode_pax_record(k, pax_kvs[k]) for k in ordered_keys if k in pax_kvs)
        out.extend(
            build_ustar_block(
                name=b"PaxHeaders/entry",
                mode=0o644,
                uid=0,
                gid=0,
                size=len(pax_payload),
                mtime_oct=0,
                typeflag=b"x",
            )
        )
        out.extend(pax_payload)
        rem = len(pax_payload) % 512
        if rem:
            out.extend(b"\x00" * (512 - rem))

    out.extend(
        build_ustar_block(
            name=ustar_name,
            mode=mode,
            uid=ustar_uid,
            gid=ustar_gid,
            size=ustar_size,
            mtime_oct=ustar_mtime,
            typeflag=typeflag,
            linkname=ustar_link,
            uname=ustar_uname,
            gname=ustar_gname,
            devmajor=devmajor,
            devminor=devminor,
            prefix=prefix,
        )
    )
    return bytes(out)


def encode_pax_entry_full(content: bytes = b"", **kwargs: object) -> bytes:
    hdr = encode_pax_entry_header(**kwargs)
    if not content:
        return hdr
    rem = len(content) % 512
    pad = b"\x00" * (512 - rem) if rem else b""
    return hdr + content + pad


def generate_all(signify_bin: pathlib.Path | None) -> dict[str, bytes]:
    outputs: dict[str, bytes] = {}
    nopass_kid, nopass_pk = load_signify_pub(KEYS_DIR / "test_nopass.pub")
    pass_kid, pass_pk = load_signify_pub(KEYS_DIR / "test_pass.pub")
    second_kid, second_pk = load_signify_pub(KEYS_DIR / "test_second.pub")

    # 1. archive_uid vectors
    zero32 = b"\x00" * 32
    uid_full = derive_archive_uid(
        PAYLOAD_PAX, 4, "golden-full", zero32, 1718400000, b"salt-full-01"
    )
    uid_dep = derive_archive_uid(
        PAYLOAD_RAW, 256, "golden-inc-raw", uid_full, CREATED_UTC_UNSPECIFIED, b"salt-dep-02"
    )
    uid_signed = derive_archive_uid(
        PAYLOAD_RAW, 4, "golden-signed", zero32, 1718400123, b"salt-signed-03"
    )

    # 2. Unsigned 3-frame archive (1-based) + replayed frame 2
    plan_sample = (
        b"/neotape-plan/1\x00\n"
        b"/archive_name/golden-full\x00\n"
        b"/created_utc/1718400000\x00\n"
        b"/1/1/f//0644/40/1718400000/1000/alice/1000/staff///hello.txt\x00\n"
    )
    content_payload = b"NeoTape golden archive payload 01234567\n"
    assert len(content_payload) == 40

    f1, lh1, fh1 = build_frame(
        payload_kind=PAYLOAD_PAX,
        block_size_kib=4,
        archive_name="golden-full",
        archive_uid=uid_full,
        base_archive_uid=zero32,
        created_utc=1718400000,
        volume_seq_num=1,
        slice_seq_num=0,
        channel_type=CH_CATALOG,
        flags=FLAG_END,
        global_frame_seq_num=1,
        channel_frame_seq_num=1,
        payload=plan_sample,
    )
    f2, lh2, fh2 = build_frame(
        payload_kind=PAYLOAD_PAX,
        block_size_kib=4,
        archive_name="golden-full",
        archive_uid=uid_full,
        base_archive_uid=zero32,
        created_utc=1718400000,
        volume_seq_num=1,
        slice_seq_num=1,
        channel_type=CH_CONTENT,
        flags=FLAG_END,
        global_frame_seq_num=2,
        channel_frame_seq_num=1,
        payload=content_payload,
    )
    f2_replay, lh2_rep, fh2_rep = build_frame(
        payload_kind=PAYLOAD_PAX,
        block_size_kib=4,
        archive_name="golden-full",
        archive_uid=uid_full,
        base_archive_uid=zero32,
        created_utc=1718400000,
        volume_seq_num=2,
        slice_seq_num=1,
        channel_type=CH_CONTENT,
        flags=FLAG_END,
        global_frame_seq_num=2,
        channel_frame_seq_num=1,
        payload=content_payload,
    )
    assert lh2 == lh2_rep and fh2 != fh2_rep

    digest_unsigned = chain_archive_digest([lh1, lh2])
    sb_unsigned = struct.pack("<QQ32s", 1, len(content_payload), digest_unsigned) + b"\x00" * 80
    f3, lh3, fh3 = build_frame(
        payload_kind=PAYLOAD_PAX,
        block_size_kib=4,
        archive_name="golden-full",
        archive_uid=uid_full,
        base_archive_uid=zero32,
        created_utc=1718400000,
        volume_seq_num=2,
        slice_seq_num=0,
        channel_type=CH_ARCHIVE_END,
        flags=FLAG_END | FLAG_SIDEBAND,
        global_frame_seq_num=3,
        channel_frame_seq_num=0,
        payload=b"",
        sideband=sb_unsigned,
    )

    outputs["unsigned_f1_catalog.bin"] = f1
    outputs["unsigned_f2_content.bin"] = f2
    outputs["unsigned_f2_replay_vol2.bin"] = f2_replay
    outputs["unsigned_f3_end.bin"] = f3

    # 3. Dependent raw archive with volume_seq_num = 0 (unspecified)
    dep_payload = b"raw-incremental-stream-bytes"
    d1, dlh1, dfh1 = build_frame(
        payload_kind=PAYLOAD_RAW,
        block_size_kib=4,
        archive_name="golden-inc-raw",
        archive_uid=uid_dep,
        base_archive_uid=uid_full,
        created_utc=CREATED_UTC_UNSPECIFIED,
        volume_seq_num=0,
        slice_seq_num=1,
        channel_type=CH_CONTENT,
        flags=FLAG_END,
        global_frame_seq_num=1,
        channel_frame_seq_num=1,
        payload=dep_payload,
    )
    dep_digest = chain_archive_digest([dlh1])
    sb_dep = struct.pack("<QQ32s", 1, len(dep_payload), dep_digest) + b"\x00" * 80
    d2, dlh2, dfh2 = build_frame(
        payload_kind=PAYLOAD_RAW,
        block_size_kib=4,
        archive_name="golden-inc-raw",
        archive_uid=uid_dep,
        base_archive_uid=uid_full,
        created_utc=CREATED_UTC_UNSPECIFIED,
        volume_seq_num=0,
        slice_seq_num=0,
        channel_type=CH_ARCHIVE_END,
        flags=FLAG_END | FLAG_SIDEBAND,
        global_frame_seq_num=2,
        channel_frame_seq_num=0,
        payload=b"",
        sideband=sb_dep,
    )
    outputs["dep_raw_f1_content.bin"] = d1
    outputs["dep_raw_f2_end.bin"] = d2

    # 4. Signed archive + 104B auth_response (produced by 3rdparty/signify)
    auth_nonce = bytes(range(32))
    if signify_bin is not None:
        s1, slh1, sfh1 = build_frame(
            payload_kind=PAYLOAD_RAW,
            block_size_kib=4,
            archive_name="golden-signed",
            archive_uid=uid_signed,
            base_archive_uid=zero32,
            created_utc=1718400123,
            volume_seq_num=1,
            slice_seq_num=1,
            channel_type=CH_CONTENT,
            flags=FLAG_END | FLAG_SIGNED,
            global_frame_seq_num=1,
            channel_frame_seq_num=1,
            payload=b"signed-frame-payload",
            signify_bin=signify_bin,
            sec_key=KEYS_DIR / "test_nopass.sec",
        )
        signed_digest = chain_archive_digest([slh1])
        sb_signed = struct.pack("<QQ32s", 1, 20, signed_digest) + b"\x00" * 80
        s2, slh2, sfh2 = build_frame(
            payload_kind=PAYLOAD_RAW,
            block_size_kib=4,
            archive_name="golden-signed",
            archive_uid=uid_signed,
            base_archive_uid=zero32,
            created_utc=1718400123,
            volume_seq_num=1,
            slice_seq_num=0,
            channel_type=CH_ARCHIVE_END,
            flags=FLAG_END | FLAG_SIGNED | FLAG_SIDEBAND,
            global_frame_seq_num=2,
            channel_frame_seq_num=0,
            payload=b"",
            sideband=sb_signed,
            signify_bin=signify_bin,
            sec_key=KEYS_DIR / "test_nopass.sec",
        )
        auth_sig72 = signify_sign_raw(
            signify_bin,
            KEYS_DIR / "test_nopass.sec",
            b"NeoTape-auth\x00" + auth_nonce + uid_signed,
        )
        auth_response_104 = uid_signed + auth_sig72
        outputs["signed_f1_content.bin"] = s1
        outputs["signed_f2_end.bin"] = s2
    else:
        s1 = (GOLDEN_DIR / "signed_f1_content.bin").read_bytes()
        s2 = (GOLDEN_DIR / "signed_f2_end.bin").read_bytes()
        slh1, sfh1 = compute_logical_and_frame_hash(s1)
        slh2, sfh2 = compute_logical_and_frame_hash(s2)
        signed_digest = chain_archive_digest([slh1])
        existing = json.loads((GOLDEN_DIR / "manifest.json").read_text(encoding="utf-8"))
        auth_response_104 = bytes.fromhex(existing["signify"]["auth_response_104_hex"])
        outputs["signed_f1_content.bin"] = s1
        outputs["signed_f2_end.bin"] = s2

    # 5. Single-violation negative frames (each recomputes frame_hash except bad_frame_hash!)
    neg_cases: dict[str, bytes] = {}

    def mutate(base: bytes, fn) -> bytes:
        buf = bytearray(base)
        fn(buf)
        return rehash_record(buf)

    neg_cases["bad_magic"] = mutate(f2, lambda b: b.__setitem__(0, ord("X")))
    neg_cases["bad_header_version"] = mutate(f2, lambda b: b.__setitem__(8, 2))
    neg_cases["bad_payload_kind"] = mutate(f2, lambda b: b.__setitem__(9, 3))
    neg_cases["bad_block_size_low"] = mutate(f2, lambda b: struct.pack_into("<H", b, 10, 3))
    neg_cases["bad_block_size_high"] = mutate(f2, lambda b: struct.pack_into("<H", b, 10, 8193))
    neg_cases["bad_record_size_mismatch"] = mutate(f2, lambda b: struct.pack_into("<H", b, 10, 8))
    neg_cases["bad_archive_reserved0"] = mutate(f2, lambda b: b.__setitem__(12, 1))
    neg_cases["bad_archive_name_no_nul"] = mutate(
        f2, lambda b: b.__setitem__(slice(16, 80), b"a" * 64)
    )
    neg_cases["bad_archive_name_nonzero_after_nul"] = mutate(f2, lambda b: b.__setitem__(78, 1))
    neg_cases["bad_archive_name_invalid_utf8"] = mutate(f2, lambda b: b.__setitem__(16, 0xFF))
    neg_cases["bad_archive_uid_zero"] = mutate(
        f2, lambda b: b.__setitem__(slice(80, 112), b"\x00" * 32)
    )
    neg_cases["bad_base_equals_uid"] = mutate(
        f2, lambda b: b.__setitem__(slice(112, 144), bytes(b[80:112]))
    )
    neg_cases["bad_archive_reserved1"] = mutate(f2, lambda b: b.__setitem__(152, 1))
    neg_cases["bad_channel_type"] = mutate(f2, lambda b: b.__setitem__(176, 3))
    neg_cases["bad_frame_reserved0"] = mutate(f2, lambda b: b.__setitem__(177, 1))
    neg_cases["bad_payload_size_overflow"] = mutate(
        f2, lambda b: struct.pack_into("<I", b, 180, 4096 - 512 + 1)
    )
    neg_cases["bad_short_non_end"] = mutate(f2, lambda b: struct.pack_into("<Q", b, 184, 0))
    neg_cases["bad_flags_reserved_bit63"] = mutate(
        f2, lambda b: struct.pack_into("<Q", b, 184, FLAG_END | (1 << 63))
    )
    neg_cases["bad_global_seq_zero"] = mutate(f2, lambda b: struct.pack_into("<Q", b, 192, 0))
    neg_cases["bad_content_slice_zero"] = mutate(f2, lambda b: struct.pack_into("<Q", b, 168, 0))
    neg_cases["bad_content_ch_seq_zero"] = mutate(f2, lambda b: struct.pack_into("<Q", b, 200, 0))
    neg_cases["bad_catalog_slice_nonzero"] = mutate(f1, lambda b: struct.pack_into("<Q", b, 168, 1))
    neg_cases["bad_catalog_ch_seq_zero"] = mutate(f1, lambda b: struct.pack_into("<Q", b, 200, 0))
    neg_cases["bad_reserved_208"] = mutate(f2, lambda b: b.__setitem__(208, 1))
    neg_cases["bad_sideband_flag_on_content"] = mutate(
        f2, lambda b: struct.pack_into("<Q", b, 184, FLAG_END | FLAG_SIDEBAND)
    )
    neg_cases["bad_sideband_nonzero_no_flag"] = mutate(f2, lambda b: b.__setitem__(280, 1))
    neg_cases["bad_archive_end_no_end_flag"] = mutate(
        f3, lambda b: struct.pack_into("<Q", b, 184, FLAG_SIDEBAND)
    )
    neg_cases["bad_archive_end_no_sideband_flag"] = mutate(
        f3, lambda b: struct.pack_into("<Q", b, 184, FLAG_END)
    )
    neg_cases["bad_archive_end_slice_nonzero"] = mutate(
        f3, lambda b: struct.pack_into("<Q", b, 168, 1)
    )
    neg_cases["bad_archive_end_ch_seq_nonzero"] = mutate(
        f3, lambda b: struct.pack_into("<Q", b, 200, 1)
    )
    neg_cases["bad_archive_end_payload_nonzero"] = mutate(
        f3, lambda b: struct.pack_into("<I", b, 180, 1)
    )
    neg_cases["bad_archive_end_sideband_reserved"] = mutate(f3, lambda b: b.__setitem__(328, 1))
    neg_cases["bad_unsigned_nonzero_sig"] = mutate(f2, lambda b: b.__setitem__(408, 1))
    neg_cases["bad_signed_zero_sig"] = mutate(
        f2, lambda b: struct.pack_into("<Q", b, 184, FLAG_END | FLAG_SIGNED)
    )
    neg_cases["bad_payload_padding_nonzero"] = mutate(f2, lambda b: b.__setitem__(512 + 40, 0xAA))
    bad_hash = bytearray(f2)
    bad_hash[480] ^= 0x01
    neg_cases["bad_frame_hash"] = bytes(bad_hash)

    for name, data in neg_cases.items():
        outputs[f"neg_{name}.bin"] = data

    # 6. PAX Encoding Profile golden vectors
    # 6a. Extractable tar (f, d, l, h, p) for bsdtar + GNU tar interop + byte-exact Rust comparison
    pax_entries = [
        # Plain ASCII short file -> no PAX header
        encode_pax_entry_full(
            b"plain-ascii\n",
            path=b"plain.txt",
            kind="f",
            mode=0o644,
            size=12,
            mtime=(1700000000, 0),
            uid=1000,
            uname=b"alice",
            gid=1000,
            gname=b"staff",
        ),
        # USTAR prefix/name split (100 + '/' + 80 = 181 bytes ASCII) -> still no PAX header!
        encode_pax_entry_full(
            b"split",
            path=(b"p" * 100) + b"/" + (b"n" * 80),
            kind="f",
            mode=0o600,
            size=5,
            mtime=(1700000001, 0),
            uid=0,
            gid=0,
        ),
        # >255 byte path -> PAX path (valid UTF-8, NO hdrcharset)
        encode_pax_entry_full(
            b"deep",
            path=(b"dir_" * 40) + b"/" + (b"file_" * 25) + b"end.txt",
            kind="f",
            mode=0o644,
            size=4,
            mtime=(1700000002, 500_000_000),
            uid=3_000_000,
            uname=b"very_long_username_exceeding_31_bytes",
            gid=3_000_001,
            gname=b"very_long_groupname_exceeding_31_bytes",
        ),
        # Valid UTF-8 non-ASCII -> PAX path, NO hdrcharset=BINARY
        encode_pax_entry_full(
            b"utf8-ok",
            path="檔案_αβγ.txt".encode("utf-8"),
            kind="f",
            mode=0o644,
            size=7,
            mtime=(-2, 0),
            uid=1000,
            gid=1000,
        ),
        # Invalid UTF-8 (CP932 bytes) -> PAX path WITH hdrcharset=BINARY
        encode_pax_entry_full(
            b"cp932-ok",
            path=b"raw_\x82\xa0_cp932.bin",
            kind="f",
            mode=0o644,
            size=8,
            mtime=(1700000003, 0),
            uid=1000,
            gid=1000,
        ),
        # Directory + hardlink to plain.txt + symlink (non-UTF-8 target) + FIFO
        encode_pax_entry_full(
            b"",
            path=b"sub",
            kind="d",
            mode=0o755,
            mtime=(1700000004, 0),
            uid=1000,
            gid=1000,
        ),
        encode_pax_entry_full(
            b"",
            path=b"sub/hardlink.txt",
            kind="h",
            mode=0o644,
            mtime=(1700000000, 0),
            uid=1000,
            gid=1000,
            link_target=b"plain.txt",
        ),
        encode_pax_entry_full(
            b"",
            path=b"sub/symlink_raw",
            kind="l",
            mode=0o777,
            mtime=(1700000005, 0),
            uid=1000,
            gid=1000,
            link_target=b"../raw_\x82\xa0_cp932.bin",
        ),
        encode_pax_entry_full(
            b"",
            path=b"sub/pipe",
            kind="p",
            mode=0o640,
            mtime=None,
            uid=None,
            gid=None,
        ),
    ]
    pax_extractable = b"".join(pax_entries) + (b"\x00" * 1024)
    outputs["pax_extractable.tar"] = pax_extractable

    # 6b. Negative sub-second mtime tar (GNU tar verified; bsdtar known quirk per R1)
    pax_neg_subsec = (
        encode_pax_entry_full(
            b"a",
            path=b"neg_075.txt",
            kind="f",
            mode=0o644,
            size=1,
            mtime=(-1, 250_000_000),
            uid=1000,
            gid=1000,
        )
        + encode_pax_entry_full(
            b"b",
            path=b"neg_125.txt",
            kind="f",
            mode=0o644,
            size=1,
            mtime=(-2, 750_000_000),
            uid=1000,
            gid=1000,
        )
        + (b"\x00" * 1024)
    )
    outputs["pax_neg_subsec.tar"] = pax_neg_subsec

    # 6c. Header-only edge cases: >8 GiB size, i64::MIN mtime + nsec, char/block devices, PAX length carry
    outputs["pax_hdr_large_size.bin"] = encode_pax_entry_header(
        path=b"huge.bin",
        kind="f",
        mode=0o644,
        size=9_000_000_000,
        mtime=(1700000000, 0),
        uid=1000,
        gid=1000,
    )
    outputs["pax_hdr_min_i64_mtime.bin"] = encode_pax_entry_header(
        path=b"ancient.bin",
        kind="f",
        mode=0o644,
        size=0,
        mtime=(-(1 << 63), 500_000_000),
        uid=0,
        gid=0,
    )
    outputs["pax_hdr_chr_blk.bin"] = encode_pax_entry_header(
        path=b"dev/null",
        kind="c",
        mode=0o666,
        mtime=(1700000000, 0),
        uid=0,
        gid=0,
        rdev=(1, 3),
    ) + encode_pax_entry_header(
        path=b"dev/sda",
        kind="b",
        mode=0o660,
        mtime=(1700000000, 0),
        uid=0,
        gid=0,
        rdev=(8, 0),
    )
    # PAX length carry boundary: key="path" -> " path=<val>\n" has len(tail)=7+len(val).
    # For len(val)=91: total = 2+98 = 100 -> 3 digits -> 101!
    outputs["pax_hdr_len_carry.bin"] = encode_pax_entry_header(
        path=b"\xc3\xa9" + (b"a" * 89),  # 91 bytes UTF-8 -> crosses 99->100->101 digit boundary
        kind="f",
        mode=0o644,
        size=0,
        mtime=(0, 0),
        uid=0,
        gid=0,
    )

    manifest = {
        "archive_uid_vectors": {
            "full": {
                "payload_kind": PAYLOAD_PAX,
                "block_size_kib": 4,
                "archive_name": "golden-full",
                "base_archive_uid_hex": zero32.hex(),
                "created_utc": 1718400000,
                "salt_hex": b"salt-full-01".hex(),
                "expected_uid_hex": uid_full.hex(),
            },
            "dependent": {
                "payload_kind": PAYLOAD_RAW,
                "block_size_kib": 256,
                "archive_name": "golden-inc-raw",
                "base_archive_uid_hex": uid_full.hex(),
                "created_utc": CREATED_UTC_UNSPECIFIED,
                "salt_hex": b"salt-dep-02".hex(),
                "expected_uid_hex": uid_dep.hex(),
            },
            "signed": {
                "payload_kind": PAYLOAD_RAW,
                "block_size_kib": 4,
                "archive_name": "golden-signed",
                "base_archive_uid_hex": zero32.hex(),
                "created_utc": 1718400123,
                "salt_hex": b"salt-signed-03".hex(),
                "expected_uid_hex": uid_signed.hex(),
            },
        },
        "signify": {
            "nopass_key_id_hex": nopass_kid.hex(),
            "nopass_pubkey_hex": nopass_pk.hex(),
            "pass_key_id_hex": pass_kid.hex(),
            "pass_pubkey_hex": pass_pk.hex(),
            "pass_passphrase": "neotape-test-pass",
            "second_key_id_hex": second_kid.hex(),
            "second_pubkey_hex": second_pk.hex(),
            "auth_nonce_hex": auth_nonce.hex(),
            "auth_archive_uid_hex": uid_signed.hex(),
            "auth_response_104_hex": auth_response_104.hex(),
        },
        "unsigned_archive": {
            "archive_uid_hex": uid_full.hex(),
            "f1_logical_hash_hex": lh1.hex(),
            "f1_frame_hash_hex": fh1.hex(),
            "f2_logical_hash_hex": lh2.hex(),
            "f2_frame_hash_hex": fh2.hex(),
            "f2_replay_frame_hash_hex": fh2_rep.hex(),
            "f3_logical_hash_hex": lh3.hex(),
            "f3_frame_hash_hex": fh3.hex(),
            "archive_digest_hex": digest_unsigned.hex(),
            "total_slices": 1,
            "total_content_bytes": len(content_payload),
        },
        "dependent_raw_archive": {
            "archive_uid_hex": uid_dep.hex(),
            "base_archive_uid_hex": uid_full.hex(),
            "d1_logical_hash_hex": dlh1.hex(),
            "d1_frame_hash_hex": dfh1.hex(),
            "d2_logical_hash_hex": dlh2.hex(),
            "d2_frame_hash_hex": dfh2.hex(),
            "archive_digest_hex": dep_digest.hex(),
        },
        "signed_archive": {
            "archive_uid_hex": uid_signed.hex(),
            "s1_logical_hash_hex": slh1.hex(),
            "s1_frame_hash_hex": sfh1.hex(),
            "s2_logical_hash_hex": slh2.hex(),
            "s2_frame_hash_hex": sfh2.hex(),
            "archive_digest_hex": signed_digest.hex(),
        },
        "negative_cases": sorted(neg_cases.keys()),
    }
    outputs["manifest.json"] = (json.dumps(manifest, indent=2) + "\n").encode("utf-8")
    return outputs


def main() -> int:
    parser = argparse.ArgumentParser(description="Generate or verify NeoTape golden test vectors.")
    parser.add_argument("--check", action="store_true", help="Verify committed golden vectors match regeneration.")
    parser.add_argument(
        "--signify",
        type=pathlib.Path,
        default=None,
        help="Path to OpenBSD signify executable (defaults to target/signify_build/signify or PATH).",
    )
    args = parser.parse_args()

    signify_bin: pathlib.Path | None = None
    if args.signify is not None:
        if args.signify.exists():
            signify_bin = args.signify
    else:
        local_default = ROOT / "target" / "signify_build" / "signify"
        if local_default.exists():
            signify_bin = local_default
        else:
            found = shutil.which("signify-openbsd") or shutil.which("signify")
            if found is not None:
                signify_bin = pathlib.Path(found)

    if not args.check and signify_bin is None:
        print(
            "error: signify executable not found (pass --signify PATH or install signify-openbsd)",
            file=sys.stderr,
        )
        return 1
    if args.check and signify_bin is None:
        checked = str(args.signify) if args.signify is not None else "target/signify_build/signify or PATH"
        print(
            f"WARNING: signify binary not found at {checked}; signed golden vectors were not independently re-verified",
            file=sys.stderr,
        )

    outputs = generate_all(signify_bin)
    if args.check:
        expected_names = set(outputs.keys())
        actual_names = {p.name for p in GOLDEN_DIR.iterdir() if p.is_file()}
        extra = sorted(actual_names - expected_names)
        if extra:
            print(f"unexpected stale golden files: {extra}", file=sys.stderr)
            return 1
        for rel, expected in sorted(outputs.items()):
            actual_path = GOLDEN_DIR / rel
            if not actual_path.exists():
                print(f"missing golden file: {actual_path}", file=sys.stderr)
                return 1
            if actual_path.read_bytes() != expected:
                print(f"mismatch in golden file: {actual_path}", file=sys.stderr)
                return 1
        print(f"Verified {len(outputs)} golden vector files cleanly.", file=sys.stderr)
        return 0

    GOLDEN_DIR.mkdir(parents=True, exist_ok=True)
    for existing in list(GOLDEN_DIR.iterdir()):
        if existing.is_file() and existing.name not in outputs:
            existing.unlink()
    for rel, data in sorted(outputs.items()):
        (GOLDEN_DIR / rel).write_bytes(data)
    print(f"Generated {len(outputs)} golden vector files in {GOLDEN_DIR}.", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
