#!/usr/bin/env python3
"""Check physical block identity and checker results across all six routes."""

import argparse
import json
import os
import re
import tempfile
from pathlib import Path

from partition_fixture import checksum, expect_error, make_ext4, partition, run, sparse_image


def exercise(binary, root):
    tree = root / "tree"
    tree.mkdir()
    files = {"tiny": b"three bytes", "large": os.urandom(64 * 1024)}
    for name, data in files.items():
        (tree / name).write_bytes(data)
    extent_source = root / "ext4"
    make_ext4(extent_source, tree, 160)
    inline_source = root / "inline"
    sparse_image(inline_source, 160)
    run("mkfs.ext4", "-q", "-b", "4096", "-O", "inline_data", "-d", tree, inline_source)
    with partition(root, 512, partition_mib=384) as (image, device):
        if Path("/run/udev/control").exists():
            run("udevadm", "wait", "--timeout=15", device)
        run("dd", f"if={inline_source}", f"of={device}", "bs=4M", "conv=fsync", "status=none")
        before = checksum(image)
        for action, flags in (("preflight", ()), ("convert", ("--commit",))):
            expect_error(binary, action, device, "ext4", "ntfs", *flags,
                         "--allow-lossy-metadata", message=b"stores file data inline")
        assert checksum(image) == before

        run("dd", f"if={extent_source}", f"of={device}", "bs=4M", "conv=fsync", "status=none")
        before = checksum(image)
        for action, flags in (("preflight", ()), ("convert", ("--commit",))):
            expect_error(binary, action, device, "ntfs", "ext4", *flags, "--unsafe",
                         "--allow-lossy-metadata", message=b"original disk locations")
        assert checksum(image) == before

        source_blocks = {
            name: [int(block) for block in run("debugfs", "-R", "blocks " + json.dumps("/" + name, ensure_ascii=False), device).split()]
            for name in files
        }
        gpt = run("sfdisk", "--dump", image)
        run(binary, "convert", device, "ext4", "ntfs", "--commit", "--allow-lossy-metadata")
        run("ntfsfix", "-n", device)
        assert run("sfdisk", "--dump", image) == gpt
        for name, data in files.items():
            assert run("ntfscat", device, f"/{name}") == data
            runs = re.findall(rb"^\s*\d+\s+(\d+)\s+(\d+)\s*$",
                              run("ntfscluster", "-F", f"/{name}", device), re.MULTILINE)
            target_blocks = []
            for start, length in runs:
                target_blocks.extend(range(int(start), int(start) + int(length)))
            assert target_blocks == source_blocks[name] and target_blocks, name
        run(binary, "convert", device, "ntfs", "ext4", "--commit", "--allow-lossy-metadata")
        run("e2fsck", "-fn", device)
        assert run("sfdisk", "--dump", image) == gpt
        for name, data in files.items():
            assert run("debugfs", "-R", f"cat /{name}", device) == data
            assert [int(block) for block in run("debugfs", "-R", "blocks " + json.dumps("/" + name, ensure_ascii=False), device).split()] == source_blocks[name]
    btrfs = root / "btrfs"
    btrfs.mkdir()
    with partition(btrfs, 512, partition_mib=384) as (image, device):
        if Path("/run/udev/control").exists():
            run("udevadm", "wait", "--timeout=15", device)
        run("dd", f"if={extent_source}", f"of={device}", "bs=4M", "conv=fsync", "status=none")
        table = run("sfdisk", "--dump", image)
        run(binary, "convert", device, "ext4", "btrfs", "--commit")
        run("btrfs", "check", "--readonly", "--check-data-csum", device)
        restored = btrfs / "restored"
        restored.mkdir()
        run("btrfs", "restore", device, restored)
        assert run("sfdisk", "--dump", image) == table
        for name, data in files.items():
            assert (restored / name).read_bytes() == data
    print("Small and large files retained their exact block locations.")


def blocks_for(device, fs, name, mount):
    if fs == "ext4":
        # `blocks` includes extent-tree index blocks on fragmented files.
        # Leaf extents describe payload only, in logical file order.
        report = run("debugfs", "-R", "dump_extents -l " + json.dumps("/" + name, ensure_ascii=False), device)
        rows = re.findall(rb"^\s*\d+/\s*\d+\s+\d+/\s*\d+\s+\d+\s*-\s*\d+\s+(\d+)\s*-\s*\d+\s+(\d+)(?:\s|$)", report, re.MULTILINE)
        return [block for start, length in rows for block in range(int(start), int(start) + int(length))]
    if fs == "ntfs":
        rows = re.findall(rb"^\s*\d+\s+(\d+)\s+(\d+)\s*$",
                          run("ntfscluster", "-F", f"/{name}", device), re.MULTILINE)
        return [block for start, size in rows for block in range(int(start), int(start) + int(size))]
    dump = run("btrfs", "inspect-internal", "dump-tree", "--noscan", "-t", "chunk", device)
    chunks = []
    for item in dump.split(b"\n\titem "):
        key = re.search(rb"CHUNK_ITEM (\d+)\)", item)
        length = re.search(rb"\blength (\d+)\b", item)
        stripes = re.findall(rb"stripe \d+ devid \d+ offset (\d+)", item)
        if key and length and len(stripes) == 1:
            start, count, disk = int(key[1]) // 4096, int(length[1]) // 4096, int(stripes[0]) // 4096
            chunks.append((start, start + count, disk))
    extents = run("filefrag", "-b4096", "-v", "--", mount / name)
    rows = re.findall(rb"^\s*\d+:\s*\d+\.\.\s*\d+:\s*(\d+)\.\.\s*\d+:\s*(\d+):", extents, re.MULTILINE)
    result = []
    for address, count in rows:
        for block in range(int(address), int(address) + int(count)):
            result.append(next(disk + block - start for start, end, disk in chunks if start <= block < end))
    return result


def six_routes(binary, root, backend_flags=()):
    root.mkdir()
    tree = root / "tree"
    tree.mkdir()
    data = os.urandom(256 * 1024)
    (tree / "payload").write_bytes(data)
    os.link(tree / "payload", tree / "alias")
    mount = root / "check"
    mount.mkdir()
    extent_source = root / "ext4"
    # Keep this fixture's payload outside Btrfs's first-megabyte reservation.
    make_ext4(extent_source, tree, 256, minimum_inodes=32768)
    with partition(root, 512, partition_mib=640) as (image, device):
        if Path("/run/udev/control").exists():
            run("udevadm", "wait", "--timeout=15", device)
        run("dd", f"if={extent_source}", f"of={device}", "bs=4M", "conv=fsync", "status=none")
        table = run("sfdisk", "--dump", image)
        expected = blocks_for(device, "ext4", "payload", mount)
        assert expected
        sequence = ("ext4", "ntfs", "btrfs", "ntfs", "ext4", "btrfs", "ext4")
        for source, target in zip(sequence, sequence[1:]):
            run(binary, "convert", device, source, target, "--commit", "--allow-lossy-metadata", *backend_flags)
            if target == "ext4":
                run("e2fsck", "-fn", device)
            elif target == "ntfs":
                run("ntfsfix", "-n", device)
            else:
                run("btrfs", "check", "--readonly", "--check-data-csum", device)
            assert run("sfdisk", "--dump", image) == table
            options = {"ext4": "ro,noload", "ntfs": "ro", "btrfs": "ro,rescue=nologreplay"}[target]
            if target == "ntfs":
                assert blocks_for(device, target, "payload", mount) == expected
                assert blocks_for(device, target, "alias", mount) == expected
            run("mount", "-t", "ntfs3" if target == "ntfs" else target, "-o", options, device, mount)
            try:
                assert (mount / "payload").read_bytes() == data
                assert (mount / "alias").stat().st_ino == (mount / "payload").stat().st_ino
                if target != "ntfs":
                    assert blocks_for(device, target, "payload", mount) == expected
            finally:
                run("umount", mount)
            print(f"{source} → {target}: original data blocks, bytes, hard link, GPT and checker verified", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="fsconverter-no-copy-") as scratch:
        exercise(args.binary.resolve(), Path(scratch))
        six_routes(args.binary.resolve(), Path(scratch) / "cycle")
