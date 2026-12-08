#!/usr/bin/env python3
"""Check direct partition preflight without modifying an existing drive."""

import argparse
import tempfile
from pathlib import Path

from partition_fixture import partition, checksum, expect_error, run

MIB = 1024**2


def exercise(binary, root):
    command = (binary, "preflight-ext4-to-btrfs")
    with partition(root, 512, partition_mib=256) as (image, device):
        # A filesystem at full partition capacity cannot share its tail with a snapshot.
        run("mkfs.ext4", "-q", "-b", "4096", device)
        before = checksum(image)
        expect_error(*command, device, message=b"leaves no usable snapshot and journal space")
        assert checksum(image) == before

        # An ext4 filesystem with a reserved physical tail is checked through a symlink.
        run("mkfs.ext4", "-q", "-b", "4096", device, str(128 * MIB // 4096))
        alias = root / "target"
        alias.symlink_to(device)
        before = checksum(image)
        report = run(*command, alias)
        assert f"{128 * MIB}..{256 * MIB - 16384} bytes".encode() in report
        expect_error(binary, "convert", image, "ext4", "btrfs", "--commit",
                     message=b"requires a GPT partition device")
        assert checksum(image) == before

        mounted = root / "mounted"
        mounted.mkdir()
        run("mount", "-t", "ext4", "-o", "ro,noload,nodev,nosuid,noexec", device, mounted)
        try:
            expect_error(*command, alias, message=b"block device is in use")
            expect_error(binary, "convert", alias, "ext4", "btrfs", "--commit",
                         message=b"block device is in use")
        finally:
            run("umount", mounted)
        assert checksum(image) == before

        run("debugfs", "-w", "-R", "set_super_value state 0", device)
        before = checksum(image)
        expect_error(*command, device, message=b"ext4 must be cleanly unmounted")
        assert checksum(image) == before

        # Direct ext4-to-Btrfs conversion requires 4 KiB filesystem blocks.
        run("mkfs.ext4", "-q", "-b", "1024", device, str(128 * MIB // 1024))
        before = checksum(image)
        expect_error(*command, device, message=b"requires feature handling beyond native")
        assert checksum(image) == before


    misaligned = root / "misaligned"
    misaligned.mkdir()
    with partition(misaligned, 512, partition_mib=256, start_sector=2049) as (image, device):
        before = checksum(image)
        expect_error(*command, device, message=b"partition is not aligned")
        assert checksum(image) == before


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="fsconverter-partition-preflight-") as directory:
        exercise(args.binary.resolve(), Path(directory))
    print("Verified aligned reserve, source integrity check, mounted refusal, and unchanged partition bytes.")
