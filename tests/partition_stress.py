#!/usr/bin/env python3
"""Verify file hashes and GPT boundaries at scale on disposable loop partitions."""

import argparse
import hashlib
import tempfile
from contextlib import contextmanager
from pathlib import Path

from partition_fixture import partition, run

MIB = 1024**2
ROUTES = ("ext4", "ntfs", "btrfs", "ntfs", "ext4", "btrfs", "ext4")


@contextmanager
def mounted(path, device, kind):
    path.mkdir(exist_ok=True)
    if kind == "ntfs":
        run("ntfs-3g", "-o", "ro,norecover,nodev,nosuid,noexec", device, path)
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
    payload = b"direct partition stress contents " * 256
    for index in range(count):
        folder = tree / f"dir-{index // 100:05d}"
        if index % 100 == 0:
            folder.mkdir()
        filename = folder / f"file-{index:06d}-à-λ.txt"
        filename.write_bytes((f"{index}:".encode() + payload)[:4096])


def digests(tree):
    result = {}
    for path in tree.rglob("*"):
        if path.is_file():
            with path.open("rb") as file:
                result[path.relative_to(tree)] = hashlib.file_digest(file, "sha256").digest()
    return result


def check_routes(binary, root, tree, expected):
    with partition(root, sector_size=512, partition_mib=1536) as (disk, device):
        if Path("/run/udev/control").exists():
            run("udevadm", "wait", "--timeout=15", device)
        # Put file extents beyond Btrfs's two low-address reservations:
        # the first MiB and the mirror at 64 MiB.
        run("mkfs.ext4", "-q", "-b", "4096", "-N", "270000", "-d", tree, device,
            str(768 * MIB // 4096))
        table = run("sfdisk", "--dump", disk)
        for origin, destination in zip(ROUTES, ROUTES[1:]):
            run(binary, "preflight", device, origin, destination, "--allow-lossy-metadata")
            run(binary, "convert", device, origin, destination, "--commit", "--allow-lossy-metadata")
            assert run("sfdisk", "--dump", disk) == table
            with mounted(root / "mount", device, destination) as result:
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
        check_routes(args.binary.resolve(), root, tree, expected)


if __name__ == "__main__":
    main()
