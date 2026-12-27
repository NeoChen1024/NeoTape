"""Cross-check hardware ACK ledger, readback logs, and suppressed replay sequences."""
import collections
import json
from pathlib import Path
import re
import sys

root = Path(sys.argv[1]).resolve()
results_data = json.loads((root / "results.json").read_text())
volume_count = results_data["volumes"]
drop_ack_seq = results_data.get("drop_ack_seq", 255)
acks = list(map(int, re.findall(r"ack frame global_seq=(\d+)", (root / "archiver.log").read_text())))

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
