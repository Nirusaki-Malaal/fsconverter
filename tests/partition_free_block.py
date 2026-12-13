#!/usr/bin/env python3
"""Loop-device tests for the free-block (redo) NTFS to ext4 backend.

Reproduces the blocked case: NTFS nearly fills the partition, so the
tail-based snapshot backend has no store. A 64 KiB tail is carved out for the
journal and locator only; the metadata records must live in blocks free in
both layouts.

Three scenarios run on disposable GPT partitions:

1. a clean conversion preserves bytes, block locations and the GPT;
2. an interruption after staging is recovered by discarding staging while
   leaving the NTFS source intact;
3. an interruption before replay is recovered by replaying the records.
"""

import argparse
import os
import re
import subprocess
import tempfile
from contextlib import contextmanager
from pathlib import Path

from partition_fixture import partition, run

TAIL_BYTES = 64 * 1024


def ntfs_blocks(device, name):
    rows = re.findall(
        rb"^\s*\d+\s+(\d+)\s+(\d+)\s*$",
        run("ntfscluster", "-f", "-F", f"/{name}", device),
        re.MULTILINE,
    )
    return [
        block
        for start, size in rows
        for block in range(int(start), int(start) + int(size))
    ]


def ext4_blocks(device, name):
    return [int(block) for block in run("debugfs", "-R", f"blocks /{name}", device).split()]


def convert(binary, device, env=None, rewrite=True):
    args = [
        binary,
        "convert",
        device,
        "ntfs",
        "ext4",
        "--commit",
        "--allow-lossy-metadata",
        "--free-block",
    ]
    if rewrite:
        args.append("--allow-data-rewrite")
    return subprocess.run(
        args,
        capture_output=True,
        env=env,
        timeout=600,
    )


@contextmanager
def shrunk_volume(root):
    """An NTFS volume shrunk by 64 KiB so only a journal tail remains."""
    root.mkdir()
    files = {
        "large": bytes(range(256)) * 128,
        "medium": b"M" * 8192,
        "small": b"S" * 4096,
        # Small enough to live inside the MFT, so it exercises mixed mode.
        "resident": b"resident value",
    }
    with partition(root, 512, partition_mib=192) as (image, device):
        run("mkntfs", "-FQ", device)
        mount = root / "mnt"
        mount.mkdir()
        run("ntfs-3g", device, mount)
        try:
            for name, data in files.items():
                (mount / name).write_bytes(data)
        finally:
            run("fusermount3", "-u", mount)

        device_bytes = int(run("blockdev", "--getsize64", device).decode())
        target = device_bytes - TAIL_BYTES
        target -= target % 4096
        run("ntfsresize", "--force", "--no-action", "--size", str(target), device)
        run("ntfsresize", "--force", "--size", str(target), device)
        # ntfsresize leaves the volume flagged for checking; a clean shutdown
        # after a check clears the dirty flag and synchronises the alternate.
        run("ntfsfix", "-d", device)
        run("udevadm", "settle", "--timeout=15")

        before = {name: ntfs_blocks(device, name) for name in files}
        # The resident file has no data clusters of its own.
        assert all(before[name] for name in ("large", "medium", "small"))
        assert not before["resident"]
        yield image, device, files, before


def verify_ext4(device, files, before):
    run("e2fsck", "-fn", device)
    for name, data in files.items():
        assert run("debugfs", "-R", f"cat /{name}", device) == data, name
        if before[name]:
            assert ext4_blocks(device, name) == before[name], name


def verify_ntfs(device, files):
    run("ntfsfix", "-n", device)
    for name, data in files.items():
        assert run("ntfscat", device, f"/{name}") == data, name


def exercise(binary, root):
    scenario = root / "strict"
    with shrunk_volume(scenario) as (image, device, files, before):
        table = run("sfdisk", "--dump", image)
        # Without mixed mode the resident file must be refused before any
        # destination write, leaving the NTFS source intact.
        result = convert(binary, device, rewrite=False)
        assert result.returncode != 0, result.stdout
        assert b"resident" in result.stderr.lower(), result.stderr
        verify_ntfs(device, files)
        assert run("sfdisk", "--dump", image) == table
    print("strict mode refused the resident file and left the source intact")

    scenario = root / "clean"
    with shrunk_volume(scenario) as (image, device, files, before):
        table = run("sfdisk", "--dump", image)
        run(binary, "preflight", device, "ntfs", "ext4",
            "--allow-lossy-metadata", "--allow-data-rewrite", "--free-block")
        run(binary, "convert", device, "ntfs", "ext4", "--commit",
            "--allow-lossy-metadata", "--allow-data-rewrite", "--free-block")
        verify_ext4(device, files, before)
        assert run("sfdisk", "--dump", image) == table
    print("clean free-block conversion preserved bytes, blocks and GPT")

    scenario = root / "discard"
    with shrunk_volume(scenario) as (image, device, files, before):
        table = run("sfdisk", "--dump", image)
        env = dict(os.environ, FSCONVERTER_TEST_ABORT_AFTER_STAGE="1")
        result = convert(binary, device, env)
        assert result.returncode != 0, result.stdout
        assert b"simulated interruption after staging" in result.stderr, result.stderr
        status = run(binary, "status", device)
        assert b"Interrupted staging" in status, status
        run(binary, "recover", device)
        verify_ntfs(device, files)
        assert run("sfdisk", "--dump", image) == table
        # The recovered partition can still be converted.
        run(binary, "convert", device, "ntfs", "ext4", "--commit",
            "--allow-lossy-metadata", "--allow-data-rewrite", "--free-block")
        verify_ext4(device, files, before)
        assert run("sfdisk", "--dump", image) == table
    print("interrupted staging was discarded and the source stayed intact")

    scenario = root / "resume"
    with shrunk_volume(scenario) as (image, device, files, before):
        table = run("sfdisk", "--dump", image)
        env = dict(os.environ, FSCONVERTER_TEST_ABORT_BEFORE_REPLAY="1")
        result = convert(binary, device, env)
        assert result.returncode != 0, result.stdout
        assert b"simulated interruption before replay" in result.stderr, result.stderr
        status = run(binary, "status", device)
        assert b"Interrupted publication" in status, status
        run(binary, "recover", device)
        verify_ext4(device, files, before)
        assert run("sfdisk", "--dump", image) == table
    print("interrupted publication was replayed, verified and completed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="fsconverter-free-block-") as scratch:
        exercise(args.binary.resolve(), Path(scratch))
