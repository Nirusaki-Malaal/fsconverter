#!/usr/bin/env python3
"""Measure recovery after interrupted native ext4-to-Btrfs partition writes."""

import argparse
import os
import re
import subprocess
import tempfile
from collections import Counter
from pathlib import Path

from partition_preview import partition
from stress import run

PAYLOAD = b"fsconverter partition recovery fixture\n"
POLICIES = ("issued", "flushed", "partial")


def edge_bytes(image):
    with image.open("rb") as disk:
        prefix = disk.read(1024**2)
        disk.seek(-1024**2, 2)
        return prefix, disk.read()


def make_fixture(root, device, seed):
    if seed.exists():
        run("dd", f"if={seed}", f"of={device}", "bs=4M", "conv=fsync", "status=none")
        return
    tree = root / "tree"
    tree.mkdir()
    (tree / "payload").write_bytes(PAYLOAD)
    run("mkfs.ext4", "-q", "-b", "4096", "-m", "0", "-d", tree, device)
    run("dd", f"if={device}", f"of={seed}", "bs=4M", "conv=sparse,fsync", "status=none")


def trace_writes(root, device):
    device = device.resolve(strict=True)
    trace = root / "writes.log"
    run(
        "strace", "-q", "-y", "-s", "0", "-o", trace, "-e",
        "trace=pwrite64,pwritev,pwritev2,write,fsync,fdatasync",
        "btrfs-convert", "--no-progress", device,
    )
    writes = []
    expected = re.compile(rf"pwrite64\(\d+<{re.escape(str(device))}>, .*?, (\d+), (\d+)\)")
    for line in trace.read_text().splitlines():
        if f"<{device}>" not in line or line.startswith("fsync("):
            continue
        match = expected.match(line)
        assert match, f"native converter used an unmodelled write or flush: {line}"
        writes.append(tuple(map(int, match.groups())))
    assert writes, "no writes recorded for target partition"
    return writes


def ext4_intact(device):
    check = subprocess.run(["e2fsck", "-fn", device], capture_output=True)
    return check.returncode == 0 and run("debugfs", "-R", "cat /payload", device) == PAYLOAD


def recover(device):
    if ext4_intact(device):
        return "ext4 intact"
    # Try native rollback even when the interrupted destination fails a full check.
    rollback = subprocess.run(["btrfs-convert", "--rollback", device], capture_output=True)
    if rollback.returncode == 0 and ext4_intact(device):
        return "Btrfs rollback"
    return "recovery failed"


def exercise(root, all_writes, require_recovery):
    hook = root / "partition-fault.so"
    run("cc", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC",
        Path(__file__).with_name("partition_fault.c"), "-o", hook, "-ldl")
    seed = root / "original.ext4"
    results = Counter()
    failures = []

    with partition(root, 512) as (image, device):
        make_fixture(root, device, seed)
        edges = edge_bytes(image)
        writes = trace_writes(root, device)
        assert edge_bytes(image) == edges
        run("btrfs", "check", "--readonly", "--check-data-csum", device)
        assert recover(device) == "Btrfs rollback", "clean native conversion could not roll back"
        critical = [
            number for number, (_, offset) in enumerate(writes, 1)
            if offset in (0, 4096, 65536, 64 * 1024**2)
        ]
        checkpoints = (range(1, len(writes) + 1) if all_writes
                       else sorted({1, len(writes), *critical}))
        for policy in POLICIES:
            for number in checkpoints:
                make_fixture(root, device, seed)
                env = dict(os.environ, LD_PRELOAD=str(hook), CONVERTER_FAULT_DEVICE=str(device),
                           CONVERTER_FAULT_AT=str(number), CONVERTER_FAULT_POLICY=policy)
                outcome = subprocess.run(["btrfs-convert", "--no-progress", device],
                                         env=env, capture_output=True, timeout=30)
                assert outcome.returncode == 77, (policy, number, outcome.returncode, outcome.stderr)
                assert edge_bytes(image) == edges, (policy, number, "partition table or disk edges changed")
                result = recover(device)
                assert edge_bytes(image) == edges, (policy, number, "recovery changed disk edges")
                results[policy, result] += 1
                if result == "recovery failed":
                    count, offset = writes[number - 1]
                    failures.append(f"{policy} write {number}/{len(writes)} at {offset} ({count} bytes)")
    for (policy, result), count in sorted(results.items()):
        print(f"{policy}: {result} ({count})")
    for failure in failures:
        print(f"Unrecovered: {failure}")
    if require_recovery:
        assert not failures, f"{len(failures)} interrupted conversions could not be recovered"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--all-writes", action="store_true")
    parser.add_argument("--require-recovery", action="store_true")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="fsconverter-partition-recovery-") as directory:
        exercise(Path(directory), args.all_writes, args.require_recovery)
