#!/usr/bin/env python3
"""Prototype persistent conversion staging in reserved space in the same partition."""

import errno
import hashlib
import os
import subprocess
import tempfile
import time
import uuid
from contextlib import contextmanager
from pathlib import Path

from partition_preview import partition
from partition_recovery import PAYLOAD, edge_bytes, ext4_intact, trace_writes
from stress import run

PREFIX = 128 * 1024**2
SECTORS = PREFIX // 512


@contextmanager
def mapping(name, table):
    run("dmsetup", "create", name, "--table", table)
    try:
        yield Path("/dev/mapper") / name
    finally:
        run("dmsetup", "remove", "--retry", name)


def check_device_claims(root, name, device):
    mountpoint = root / "claim-mount"
    mountpoint.mkdir()
    run("mkfs.ext4", "-q", "-b", "4096", device, str(PREFIX // 4096))
    table = f"0 {SECTORS} linear {device} 0"
    command = ["mount", "-t", "ext4", "-o", "ro,noload,nodev,nosuid,noexec", device, mountpoint]
    run(*command)
    try:
        attempt = subprocess.run(["dmsetup", "create", name, "--table", table], capture_output=True)
        if attempt.returncode == 0:
            run("dmsetup", "remove", "--retry", name)
            raise AssertionError("a mounted partition accepted a write-capable mapping")
        assert b"Device or resource busy" in attempt.stderr, attempt.stderr
    finally:
        run("umount", mountpoint)

    with mapping(name, table):
        attempt = subprocess.run(command, capture_output=True)
        if attempt.returncode == 0:
            run("umount", mountpoint)
            raise AssertionError("the source partition mounted while held by device mapper")
        # A holder excludes other kernel claims, not unrelated raw writers.
        try:
            fd = os.open(device, os.O_RDONLY | os.O_EXCL)
        except OSError as error:
            assert error.errno == errno.EBUSY, error
        else:
            os.close(fd)
            raise AssertionError("a second exclusive owner opened the partition")
    print("Verified mounted partitions reject mapper setup and an active mapper excludes new mount/exclusive claims.")


def digest_prefix(device):
    digest = hashlib.sha256()
    with device.open("rb") as stream:
        remaining = PREFIX
        while remaining:
            chunk = stream.read(min(1024**2, remaining))
            assert chunk, f"short read from {device}"
            digest.update(chunk)
            remaining -= len(chunk)
    return digest.digest()


def reset_cow(cow):
    with cow.open("r+b", buffering=0) as stream:
        assert stream.write(bytes(4096)) == 4096
        os.fsync(stream.fileno())


def interrupt_stage(hook, name, data, cow, original, checkpoint):
    with mapping(name, f"0 {SECTORS} snapshot {data} {cow} P 8") as snapshot:
        environment = dict(
            os.environ, LD_PRELOAD=str(hook), CONVERTER_FAULT_DEVICE=str(snapshot),
            CONVERTER_FAULT_AT=str(checkpoint), CONVERTER_FAULT_POLICY="partial",
        )
        result = subprocess.run(["btrfs-convert", "--no-progress", snapshot],
                                env=environment, capture_output=True, timeout=30)
        assert result.returncode == 77, result.stderr
    assert digest_prefix(data) == original
    assert ext4_intact(data)
    reset_cow(cow)
    # An interrupted conversion may be discarded without writing its partial result.
    with mapping(name, f"0 {SECTORS} snapshot {data} {cow} P 8") as snapshot:
        assert digest_prefix(snapshot) == original
    print(f"Interrupted at staged write {checkpoint}. Discarded the snapshot and left ext4 intact.")


def merge_progress(name):
    status = run("dmsetup", "status", name).decode().split()
    assert len(status) == 5 and status[2] == "snapshot-merge", status
    return int(status[3].split("/")[0]) - int(status[4])


def merge_snapshot(name, data, delayed, cow, originally_used, original, expected):
    with mapping(name, f"0 {SECTORS} snapshot-merge {delayed} {cow} P 8"):
        deadline = time.monotonic() + 15
        while True:
            remaining = merge_progress(name)
            assert remaining > 0, "merge completed before interruption"
            if remaining < originally_used:
                run("dmsetup", "suspend", "--noflush", name)
                break
            assert time.monotonic() < deadline, remaining
            time.sleep(0.02)
    interrupted = digest_prefix(data)
    assert interrupted not in (original, expected), "did not interrupt a partially merged volume"
    print(f"Stopped delivery mid-merge with {remaining} sectors pending.")
    with mapping(name, f"0 {SECTORS} snapshot-merge {data} {cow} P 8"):
        deadline = time.monotonic() + 10
        while merge_progress(name):
            assert time.monotonic() < deadline
            time.sleep(0.02)


def exercise(root):
    hook = root / "partition-fault.so"
    run("cc", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC",
        Path(__file__).with_name("partition_fault.c"), "-o", hook, "-ldl")
    tree = root / "tree"
    tree.mkdir()
    (tree / "payload").write_bytes(PAYLOAD)
    token = "fsctest-" + uuid.uuid4().hex[:12]
    with partition(root, 512, partition_mib=256) as (image, device):
        edges = edge_bytes(image)
        check_device_claims(root, f"{token}-claim", device)
        with mapping(f"{token}-data", f"0 {SECTORS} linear {device} 0") as data, mapping(
            f"{token}-cow", f"0 {SECTORS} linear {device} {SECTORS}"
        ) as cow:
            run("mkfs.ext4", "-q", "-b", "4096", "-m", "0", "-d", tree, data)
            original = digest_prefix(data)
            name = f"{token}-txn"
            table = f"0 {SECTORS} snapshot {data} {cow} P 8"
            with mapping(name, table) as snapshot:
                writes = trace_writes(root, snapshot)
                run("btrfs", "check", "--readonly", "--check-data-csum", snapshot)
            reset_cow(cow)
            # Stop at the first write to the beginning of the original volume,
            # where the unprotected upstream conversion can lose mountability.
            critical = next(index for index, (_, offset) in enumerate(writes, 1) if offset == 0)
            interrupt_stage(hook, name, data, cow, original, critical)
            with mapping(name, table) as snapshot:
                run("btrfs-convert", "--no-progress", snapshot)
                run("btrfs", "check", "--readonly", "--check-data-csum", snapshot)
                expected = digest_prefix(snapshot)
            assert digest_prefix(data) == original
            with mapping(name, table) as snapshot:
                assert digest_prefix(snapshot) == expected
                status = run("dmsetup", "status", name).decode().split()
                originally_used = int(status[-2].split("/")[0]) - int(status[-1])
                assert originally_used > 0
            print("Verified the staged Btrfs image survived reattaching its persistent snapshot.")
            with mapping(f"{token}-delay", f"0 {SECTORS} delay {data} 0 0 {data} 0 100") as delayed:
                merge_snapshot(f"{token}-merge", data, delayed, cow, originally_used, original, expected)
            assert digest_prefix(data) == expected
        probe = run("blkid", "-p", "-s", "TYPE", "-o", "value", device)
        assert probe.strip() == b"btrfs", probe
        run("btrfs", "check", "--readonly", "--check-data-csum", device)
        assert edge_bytes(image) == edges
    print("Merged verified Btrfs bytes onto the same partition while preserving disk edges.")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="fsconverter-partition-snapshot-") as directory:
        exercise(Path(directory))
