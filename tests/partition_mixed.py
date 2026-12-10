#!/usr/bin/env python3
"""Exercise opt-in resident NTFS rewriting on disposable GPT partitions."""
import argparse
import os
import subprocess
import hashlib
import tempfile
from pathlib import Path
from partition_fixture import partition, run, make_ntfs
from partition_no_copy import blocks_for


def exercise(root, cli, gui):
    volume = root / "source.ntfs"
    mount = root / "seed"
    entries = {"resident": b"small resident file\x00\xff", "regular": b"preserve these blocks" * 8192, "empty": b""}
    make_ntfs(volume, mount, entries, mib=256)
    run("ntfs-3g", volume, mount)
    try:
        os.link(mount / "resident", mount / "alias")
    finally:
        run("fusermount3", "-u", mount)
    for target in ("ext4", "btrfs"):
        for mode in ("cli", "gui", "gui-fast"):
            fixture = root / f"{target}-{mode}"
            fixture.mkdir()
            with partition(fixture, 512, 640) as (disk, device):
                run("udevadm", "wait", "--timeout=15", device)
                run("dd", f"if={volume}", f"of={device}", "bs=1M", "conv=fsync", "status=none")
                def original_hash():
                    digest = hashlib.sha256()
                    with disk.open("rb") as file:
                        file.seek(1024**2)
                        for _ in range(256):
                            digest.update(file.read(1024**2))
                    return digest.digest()
                before = original_hash()
                expected_blocks = blocks_for(device, "ntfs", "regular", mount)
                assert expected_blocks
                table = run("sfdisk", "--dump", disk)
                uuid = run("lsblk", "-ndo", "PARTUUID", device).decode().strip()
                if mode == "cli":
                    command = [cli, "convert", device, "ntfs", target, "--commit", "--allow-lossy-metadata"]
                else:
                    command = [gui, "--worker", "convert", device, uuid, "ntfs", target, "yes"]
                    if mode == "gui-fast":
                        command += ["--skip-content-verification"]
                strict = subprocess.run(command, capture_output=True, timeout=120)
                assert strict.returncode and b"resident file data" in strict.stderr, strict.stderr
                # The journal tail can change on staging failure. Original
                # NTFS file bytes must remain readable and intact.
                assert run("ntfscat", device, "/resident") == entries["resident"]
                run(cli, "recover", device)
                assert original_hash() == before
                command += ["--allow-data-rewrite"]
                result = subprocess.run(command, capture_output=True, timeout=120)
                assert result.returncode == 0, result.stderr.decode(errors="replace")
                assert b"in 1 resident NTFS files (1 allocated clusters)" in result.stdout, result.stdout
                run("mount", "-t", target, "-o", "ro", device, mount)
                try:
                    assert blocks_for(device, target, "regular", mount) == expected_blocks
                    assert run("sfdisk", "--dump", disk) == table
                    for name, value in entries.items():
                        assert (mount / name).read_bytes() == value, (target, mode, name)
                    assert (mount / "alias").stat().st_ino == (mount / "resident").stat().st_ino
                finally:
                    run("umount", mount)
                if target == "ext4":
                    run("e2fsck", "-fn", device)
                else:
                    run("btrfs", "check", "--readonly", "--check-data-csum", device)
                print(f"{target} {mode}: strict refusal, mixed resident bytes, hardlink and filesystem checks passed", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cli", type=Path)
    parser.add_argument("gui", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="fsconverter-mixed-") as directory:
        exercise(Path(directory), args.cli.resolve(), args.gui.resolve())
