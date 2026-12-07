#!/usr/bin/env python3
"""Check raw partition preview on a disposable GPT disk attached through a loop device."""

import argparse
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path

from stress import checksum, expect_error, run, sparse_image


@contextmanager
def partition(root, sector_size, partition_mib=128, start_sector=None):
    image = root / "disk.img"
    sparse_image(image, partition_mib + 16)
    loop = Path(run(
        "losetup", "--find", "--show", "--partscan", "--sector-size", str(sector_size), image,
    ).decode().strip())
    try:
        start = 1024 * 1024 // sector_size if start_sector is None else start_sector
        length = partition_mib * 1024**2 // sector_size
        run("sfdisk", loop, input=f"label: gpt\nstart={start}, size={length}, type=linux\n".encode())
        device = Path(f"{loop}p1")
        deadline = time.monotonic() + 10
        while not device.is_block_device() and time.monotonic() < deadline:
            time.sleep(0.05)
        assert device.is_block_device(), f"missing loop partition {device}"
        yield image, device
    finally:
        run("losetup", "--detach", loop)


def test_preview(root, binary, sector_size):
    root.mkdir()
    tree = root / "tree"
    tree.mkdir()
    (tree / "payload").write_bytes(b"disposable partition fixture")
    with partition(root, sector_size) as (image, device):
        run("mkfs.ext4", "-q", "-b", "4096", "-m", "0", "-d", tree, device)
        before = checksum(image)

        if sector_size == 4096:
            expect_error(binary, device, message=b"requires 512-byte logical sectors")
            assert checksum(image) == before
            return

        alias = root / "by-name"
        alias.symlink_to(device)
        report = run(binary, alias)
        assert b"part_start=2048s" in report
        assert b"Committed to disk:       false" in report
        assert checksum(image) == before
        expect_error(binary, device, "--commit", message=b"source must be a regular image file")
        assert checksum(image) == before

        mounted = root / "mounted"
        mounted.mkdir()
        run("mount", "-t", "ext4", "-o", "ro,noload,nodev,nosuid,noexec", device, mounted)
        try:
            expect_error(binary, device, message=b"block device is in use")
        finally:
            run("umount", mounted)
        assert checksum(image) == before


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="fsconverter-partition-preview-") as directory:
        root = Path(directory)
        for size in (512, 4096):
            test_preview(root / str(size), args.binary.resolve(), size)
    print("Verified partition offset, unchanged source, mounted-device refusal, and 4 Kn guard.")
