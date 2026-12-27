"""Cross-check hardware ACK ledger, readback logs or captured records, and retry identity."""
import collections
import csv
import json
from pathlib import Path
import re
import sys

root = Path(sys.argv[1]).resolve()
results_data = json.loads((root / "results.json").read_text())
volume_count = results_data["volumes"]
drop_ack_seq = results_data.get("drop_ack_seq", 255)
acks = list(map(int, re.findall(r"ack frame global_seq=(\d+)", (root / "archiver.log").read_text())))

if (root / "volume-1/records.tsv").exists():
    # Captured spool mode: verify raw v1 frame bytes and retry logical-image equality.
    # header_version = 1 normalization masks: volume_seq_num (160..168),
    # signature (408..480), frame_hash (480..512).
    rows = []
    volumes = []
    seen = []
    for volume in range(1, volume_count + 1):
        seen += [
            int(row["global"])
            for row in csv.DictReader((root / f"volume-{volume}/records.tsv").open(), delimiter="\t")
            if row["event"] == "record"
        ]
    retried = {sequence for sequence, count in collections.Counter(seen).items() if count > 1}
    retry_images = {sequence: [] for sequence in retried}
    for volume in range(1, volume_count + 1):
        directory = root / f"volume-{volume}"
        offsets = {}
        current = []
        for row in csv.DictReader((directory / "records.tsv").open(), delimiter="\t"):
            if row["event"] != "record":
                continue
            sequence, file_number = int(row["global"]), int(row["file"])
            size = int(row["bytes"])
            offset = offsets.get(file_number, 0)
            if sequence in retried:
                path = directory / f"NT{file_number:06d}.NTS"
                with path.open("rb") as stream:
                    stream.seek(offset)
                    image = bytearray(stream.read(size))
                if len(image) != size:
                    raise RuntimeError("truncated captured retry")
                for start, count in ((160, 8), (408, 72), (480, 32)):
                    image[start : start + count] = bytes(count)
                retry_images[sequence].append(bytes(image))
            offsets[file_number] = offset + size
            current.append(sequence)
            rows.append((volume, row))
        if current != list(range(current[0], current[-1] + 1)):
            raise RuntimeError(f"non-contiguous readback in volume {volume}")
        for file_number, size in offsets.items():
            path = directory / f"NT{file_number:06d}.NTS"
            if path.stat().st_size != size:
                raise RuntimeError("capture file length disagrees with record ledger")
        volumes.append(
            dict(
                volume=volume,
                records=len(current),
                first=current[0],
                last=current[-1],
                bytes=sum(offsets.values()),
            )
        )
    sequence = [int(row["global"]) for _, row in rows]
    unique = sorted(set(sequence))
    if not unique or unique != list(range(1, unique[-1] + 1)):
        raise RuntimeError("archive-global readback gap (expected 1-based contiguous sequence)")
    if drop_ack_seq > 0 and (drop_ack_seq not in retried or len(sequence) - len(unique) != len(retried)):
        raise RuntimeError("unexpected retry set")
    for images in retry_images.values():
        if len(images) != 2 or images[0] != images[1]:
            raise RuntimeError("normalized retry record equivalence failed")
    if acks != unique:
        raise RuntimeError("producer ACK ledger differs from readback logical sequence")
    if int(rows[-1][1]["channel"]) != 255:
        raise RuntimeError("last physical record is not archive_end")
    prefix = (root / "volume-1/prefix.bin").read_bytes()
    bundle = (root / "recovery.tar").read_bytes()
    if not prefix.startswith(bundle) or any(prefix[len(bundle) :]):
        raise RuntimeError("recovery bundle bytes or padding differ from source")
    result = dict(
        passed=True,
        mode="captured-records",
        recovery_bundle_verified=True,
        volumes=volumes,
        unique_records=len(unique),
        physical_records=len(rows),
        suppressed_replays=sorted(retried),
        source_comparison=results_data["source_comparison"],
    )
else:
    # Direct neotape-read --debug mode (run_lto5.py).
    volumes = []
    sequence = []
    for volume in range(1, volume_count + 1):
        read_log = (root / f"v{volume}-read.log").read_text()
        current = [int(m.group(1)) for m in re.finditer(r"acked global_seq=(\d+)", read_log)]
        if not current or current != list(range(current[0], current[-1] + 1)):
            raise RuntimeError(f"non-contiguous readback in volume {volume}")
        volumes.append(
            dict(volume=volume, records=len(current), first=current[0], last=current[-1])
        )
        sequence.extend(current)
    unique = sorted(set(sequence))
    if not unique or unique != list(range(1, unique[-1] + 1)):
        raise RuntimeError("archive-global readback gap (expected 1-based contiguous sequence)")
    retried = sorted(seq for seq, cnt in collections.Counter(sequence).items() if cnt > 1)
    if drop_ack_seq > 0 and drop_ack_seq not in retried:
        raise RuntimeError(
            f"expected lost-ACK retry at global_seq={drop_ack_seq} missing from readback"
        )
    if acks != unique:
        raise RuntimeError("producer ACK ledger differs from readback logical sequence")
    extractor_log = (root / "extractor.log").read_text()
    suppressed = sorted(
        int(m.group(1))
        for m in re.finditer(r"suppressed replay global_seq=(\d+)", extractor_log)
    )
    if suppressed != retried:
        raise RuntimeError(
            f"extractor suppressed replays {suppressed} differ from readback duplicates {retried}"
        )
    result = dict(
        passed=True,
        mode="read-debug-logs",
        volumes=volumes,
        unique_records=len(unique),
        physical_records=len(sequence),
        suppressed_replays=suppressed,
        source_comparison=results_data["source_comparison"],
    )

(root / "audit.json").write_text(json.dumps(result, indent=2))
print(json.dumps(result, indent=2))
