"""Create a clean test source snapshot, SHA-256 manifest, Plan v1, and BOT recovery bundle.

Supports one or more SOURCE directories. By default, copies readable regular files,
symlinks, and directories into RUN_DIR/source/ (skipping unreadable entries and
non-archivable special files such as Unix sockets) up to --target-gib GiB. With
--in-place (single source only), hashes and plans SOURCE where it stands.
"""
import argparse
import concurrent.futures
import hashlib
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys


def parse_args():
    parser = argparse.ArgumentParser(
        description="Prepare a test snapshot, independent SHA-256 manifest, Plan v1, and BOT bundle."
    )
    parser.add_argument("sources", nargs="+", type=Path, help="One or more source directories.")
    parser.add_argument("--root", required=True, type=Path, help="New run directory for outputs.")
    parser.add_argument("--planner", required=True, type=Path, help="Path to neotape-plan binary.")
    parser.add_argument(
        "--target-gib",
        type=float,
        default=36.5,
        help="Target regular-file data size in GiB (<= 0 selects all readable files; default 36.5).",
    )
    parser.add_argument(
        "--small-mib",
        type=float,
        default=64.0,
        help="Maximum MiB of small files (<= 256 KiB) placed into slice 1 (default 64).",
    )
    parser.add_argument(
        "--slice-gib",
        type=float,
        default=8.0,
        help="Target size in GiB for slices 2+ (default 8).",
    )
    parser.add_argument(
        "--archive-name",
        default="lto5-hardware-v1",
        help="Archive name embedded in source.plan (default lto5-hardware-v1).",
    )
    parser.add_argument(
        "--in-place",
        action="store_true",
        help="Hash and plan a single SOURCE directory in place without copying.",
    )
    return parser.parse_args()


def collect_entries(sources, in_place):
    if in_place and len(sources) != 1:
        raise RuntimeError("--in-place supports exactly one source directory")

    seen_roots = set()
    files = []
    links = []
    skipped = 0

    def on_walk_error(err):
        nonlocal skipped
        skipped += 1
        print(f"warning: skipping unreadable directory {err.filename}: {err.strerror}", file=sys.stderr)

    for src in sources:
        src_resolved = src.resolve()
        prefix = Path(src_resolved.name) if len(sources) > 1 else Path(".")
        if len(sources) > 1:
            if prefix in seen_roots:
                raise RuntimeError(f"duplicate source basename: {prefix}")
            seen_roots.add(prefix)

        for directory, dirs, names in os.walk(src_resolved, followlinks=False, onerror=on_walk_error):
            # Prune unreadable subdirectories before descending.
            readable_dirs = []
            for d in dirs:
                dpath = Path(directory) / d
                if os.access(dpath, os.R_OK | os.X_OK):
                    readable_dirs.append(d)
                else:
                    skipped += 1
                    print(f"warning: skipping unreadable directory {dpath}", file=sys.stderr)
            dirs[:] = readable_dirs

            for name in dirs + names:
                path = Path(directory) / name
                try:
                    info = path.lstat()
                except OSError as err:
                    skipped += 1
                    print(f"warning: lstat failed for {path}: {err}", file=sys.stderr)
                    continue
                rel = path.relative_to(src_resolved)
                snap_rel = rel if prefix == Path(".") else prefix / rel
                if stat.S_ISLNK(info.st_mode):
                    links.append((path, snap_rel, info))
                elif stat.S_ISREG(info.st_mode):
                    if not os.access(path, os.R_OK):
                        skipped += 1
                        print(f"warning: skipping unreadable file {path}", file=sys.stderr)
                        continue
                    files.append((path, snap_rel, info))
                elif not stat.S_ISDIR(info.st_mode):
                    skipped += 1
    return files, links, skipped


def select_files(files, target_gib, small_mib, in_place):
    small_limit = int(small_mib * 1024**2)
    small, small_bytes = [], 0
    for entry in sorted(files, key=lambda e: str(e[1])):
        if entry[2].st_size <= 256 * 1024 and small_bytes < small_limit:
            small.append(entry)
            small_bytes += entry[2].st_size
    chosen = {snap_rel for _, snap_rel, _ in small}
    selected = list(small)
    total = small_bytes
    unlimited = in_place or target_gib <= 0
    target_bytes = float("inf") if unlimited else int(target_gib * 1024**3)
    for entry in sorted(files, key=lambda e: (-e[2].st_size, str(e[1]))):
        if entry[1] not in chosen and total < target_bytes:
            selected.append(entry)
            chosen.add(entry[1])
            total += entry[2].st_size
    return small, selected, total


def copy_or_hash_regular(entry, snapshot, in_place):
    src_path, snap_rel, original = entry
    digest = hashlib.sha256()
    if in_place:
        with src_path.open("rb") as inp:
            while block := inp.read(4 * 1024**2):
                digest.update(block)
    else:
        destination = snapshot / snap_rel
        destination.parent.mkdir(parents=True, exist_ok=True)
        with src_path.open("rb") as inp, destination.open("xb") as out:
            while block := inp.read(4 * 1024**2):
                digest.update(block)
                out.write(block)
        # Preserve file mode (ensure owner-readable for deterministic archiving) and mtime.
        mode = stat.S_IMODE(original.st_mode) | 0o400
        os.chmod(destination, mode)
        os.utime(destination, ns=(original.st_atime_ns, original.st_mtime_ns))
    after = src_path.lstat()
    if (original.st_ino, original.st_size, original.st_mtime_ns) != (
        after.st_ino,
        after.st_size,
        after.st_mtime_ns,
    ):
        if in_place:
            raise RuntimeError(f"source changed while reading: {src_path}")
        destination.unlink(missing_ok=True)
        print(f"warning: skipping file modified during snapshot: {src_path}", file=sys.stderr)
        return None
    recorded_mode = stat.S_IMODE(original.st_mode) if in_place else (stat.S_IMODE(original.st_mode) | 0o400)
    return dict(
        path=str(snap_rel),
        kind="f",
        size=original.st_size,
        sha256=digest.hexdigest(),
        mode=recorded_mode,
    )


def repack_plan_v1(base_plan_path, out_plan_path, smoke_paths, small_mib, slice_gib):
    records = base_plan_path.read_bytes().split(b"\0\n")
    directives = []
    entries = []
    for record in records:
        if not record:
            continue
        if (
            record == b"/neotape-plan/1"
            or record.startswith(b"/archive_name/")
            or record.startswith(b"/created_utc/")
            or record.startswith(b"/chdir/")
        ):
            directives.append(record)
        elif record.startswith(b"/link/") or record.startswith(b"/nlink/"):
            if not entries:
                raise RuntimeError("sub-record appeared before any main plan record")
            entries[-1][1].append(record)
        else:
            fields = record[1:].split(b"/", 13)
            if len(fields) != 14:
                raise RuntimeError(f"invalid Plan v1 record (expected 14 fields, got {len(fields)})")
            entries.append((fields, []))

    if not directives or directives[0] != b"/neotape-plan/1":
        raise RuntimeError("base.plan missing /neotape-plan/1 version header")

    # Group each hardlink immediately after its target so repacking never splits
    # a hardlink from its target across a slice boundary.
    hardlinks_by_target = {}
    primary_entries = []
    for fields, subs in entries:
        if fields[2] == b"h":
            target = next((s[len(b"/link/") :] for s in subs if s.startswith(b"/link/")), None)
            if target is None:
                raise RuntimeError(f"hardlink missing /link/ sub-record: {fields[13]!r}")
            hardlinks_by_target.setdefault(target, []).append((fields, subs))
        else:
            primary_entries.append((fields, subs))

    front, back = [], []
    for fields, subs in primary_entries:
        kind = fields[2]
        path_bytes = fields[13]
        group = [(fields, subs)] + hardlinks_by_target.pop(path_bytes, [])
        if kind != b"f" or path_bytes.removeprefix(b"./") in smoke_paths:
            front.extend(group)
        else:
            back.extend(group)
    if hardlinks_by_target:
        orphan = next(iter(hardlinks_by_target))
        raise RuntimeError(f"hardlink target not found in plan: {orphan!r}")

    output = bytearray()
    for d in directives:
        output.extend(d + b"\0\n")

    slice1_limit = max(1, int(small_mib * 1024**2))
    slice_n_limit = max(1, int(slice_gib * 1024**3))
    slice_no, file_no, used = 1, 1, 0
    target_slice = {}
    for fields, subs in front + back:
        kind = fields[2]
        size = int(fields[5])
        limit = slice1_limit if slice_no == 1 else slice_n_limit
        can_split = kind != b"h"
        if can_split and file_no > 1 and size > 0 and used + size > limit:
            slice_no, file_no, used = slice_no + 1, 1, 0
        if kind == b"h":
            target = next((s[len(b"/link/") :] for s in subs if s.startswith(b"/link/")), None)
            if target in target_slice and target_slice[target] != slice_no:
                raise RuntimeError(f"hardlink split across slices: {fields[13]!r}")
        fields[0], fields[1] = str(slice_no).encode(), str(file_no).encode()
        if any(s.startswith(b"/nlink/") for s in subs):
            target_slice[fields[13]] = slice_no
        output.extend(b"/" + b"/".join(fields) + b"\0\n")
        for s in subs:
            output.extend(s + b"\0\n")
        file_no += 1
        used += size
    out_plan_path.write_bytes(output)
    return slice_no


def main():
    opts = parse_args()
    root = opts.root.resolve()
    planner = opts.planner.resolve()
    root.mkdir(parents=True, exist_ok=True)
    snapshot = opts.sources[0].resolve() if opts.in_place else root / "source"
    if not opts.in_place:
        snapshot.mkdir()

    files, links, skipped = collect_entries(opts.sources, opts.in_place)
    small, selected, total = select_files(files, opts.target_gib, opts.small_mib, opts.in_place)
    print(
        f"selected_files={len(selected)} links={len(links)} skipped={skipped} "
        f"bytes={total} GiB={total / 1024**3:.3f}",
        flush=True,
    )

    with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
        futures = [
            pool.submit(copy_or_hash_regular, entry, snapshot, opts.in_place)
            for entry in selected
        ]
        manifest = [item for item in (f.result() for f in futures) if item is not None]

    for src_path, snap_rel, _ in links:
        try:
            target = os.readlink(src_path)
        except OSError as err:
            print(f"warning: readlink failed for {src_path}: {err}", file=sys.stderr)
            continue
        if not opts.in_place:
            destination = snapshot / snap_rel
            destination.parent.mkdir(parents=True, exist_ok=True)
            destination.symlink_to(target)
        manifest.append(dict(path=str(snap_rel), kind="l", target=target))

    for directory, _, _ in os.walk(snapshot, topdown=False):
        relative = Path(directory).relative_to(snapshot)
        if str(relative) != ".":
            if not opts.in_place:
                os.chmod(directory, 0o755)
            manifest.append(dict(path=str(relative), kind="d"))

    (root / "source-manifest.json").write_text(json.dumps(manifest, indent=2, ensure_ascii=True))

    slice_arg = f"{max(1, int(opts.slice_gib))}G"
    subprocess.run(
        [
            str(planner),
            "-C",
            str(snapshot),
            "--archive-name",
            opts.archive_name,
            "-o",
            str(root / "base.plan"),
            "--slice-size",
            slice_arg,
            ".",
        ],
        check=True,
    )

    smoke_paths = {os.fsencode(str(snap_rel)) for _, snap_rel, _ in small}
    slices = repack_plan_v1(
        root / "base.plan",
        root / "source.plan",
        smoke_paths,
        opts.small_mib,
        opts.slice_gib,
    )

    repo_root = Path(__file__).resolve().parents[2]
    bundle_builder = repo_root / "rescue" / "build_bundle.sh"
    subprocess.run([str(bundle_builder), str(root / "recovery.tar")], check=True)
    print(f"manifest_entries={len(manifest)} slices={slices}", flush=True)


if __name__ == "__main__":
    main()
