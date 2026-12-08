#!/usr/bin/env python3
"""Verify file hashes and GPT boundaries at scale on disposable loop partitions."""

import argparse
import hashlib
import tempfile
from contextlib import contextmanager
from pathlib import Path

from partition_preview import partition
from stress import run, sparse_image

MIB = 1024**2
FILESYSTEMS = ("ext4", "btrfs", "ntfs")


@contextmanager
def mounted(path, device, kind, readonly=True):
    path.mkdir(exist_ok=True)
    if kind == "ntfs":
        mode = "ro,norecover" if readonly else "rw"
        run("ntfs-3g", "-o", f"{mode},nodev,nosuid,noexec", device, path)
        unmount = ("fusermount3", "-u")
    else:
        mode = "noload" if kind == "ext4" else "rescue=nologreplay"
        run("mount", "-t", kind, "-o", f"ro,{mode},nodev,nosuid,noexec", device, path)
        unmount = ("umount",)
    try:
        yield path
    finally:
        run(*unmount, path)


def make_files(tree, count):
    tree.mkdir()
    payload = b"direct partition stress contents " * 128
    for index in range(count):
        folder = tree / f"dir-{index // 100:05d}"
        if index % 100 == 0:
            folder.mkdir()
        filename = folder / f"file-{index:06d}-à-λ.txt"
        filename.write_bytes(f"{index}:".encode() + payload[:index % 3500])


def digests(tree):
    result = {}
    for path in tree.rglob("*"):
        if path.is_file():
            with path.open("rb") as file:
                result[path.relative_to(tree)] = hashlib.file_digest(file, "sha256").digest()
    return result


def populate(origin, root, device, tree):
    if origin == "ext4":
        run("mkfs.ext4", "-q", "-b", "4096", "-d", tree, device, str(384 * MIB // 4096))
    elif origin == "btrfs":
        run("mkfs.btrfs", "-q", "-K", "--mixed", "--byte-count", str(384 * MIB), "-r", tree, device)
    else:
        seed = root / "seed.ntfs"
        sparse_image(seed, 384)
        run("mkntfs", "-FQq", "-p", "2048", seed)
        with mounted(root / "mount", seed, "ntfs", readonly=False) as mount:
            run("cp", "-r", f"{tree}/.", mount)
        run("dd", f"if={seed}", f"of={device}", "bs=1M", "conv=fsync", "status=none")
        seed.unlink()


def check_route(binary, root, tree, origin, destination, expected):
    with tempfile.TemporaryDirectory(prefix=f"{origin}-{destination}-", dir=root) as scratch:
        fixture = Path(scratch)
        with partition(fixture, sector_size=512, partition_mib=768) as (disk, device):
            if Path("/run/udev/control").exists():
                run("udevadm", "wait", "--timeout=15", device)
            table = run("sfdisk", "--dump", disk)
            populate(origin, fixture, device, tree)
            run(binary, "preflight", device, origin, destination)
            consent = ["--allow-lossy-metadata"] if origin == "ntfs" else []
            run(binary, "convert", device, origin, destination, "--commit", *consent)
            assert run("sfdisk", "--dump", disk) == table
            with mounted(fixture / "mount", device, destination) as result:
                assert digests(result) == expected
            print(f"{origin} to {destination}: {len(expected)} file hashes and GPT verified", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--files", type=int, default=20000)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="fsconverter-partition-stress-") as scratch:
        root = Path(scratch)
        tree = root / "tree"
        make_files(tree, args.files)
        expected = digests(tree)
        for origin in FILESYSTEMS:
            for destination in FILESYSTEMS:
                if origin != destination:
                    check_route(args.binary.resolve(), root, tree, origin, destination, expected)


if __name__ == "__main__":
    main()
