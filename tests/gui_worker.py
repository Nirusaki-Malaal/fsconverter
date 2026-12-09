#!/usr/bin/env python3
"""Check the desktop worker on disposable partitions without a display server."""

import argparse
import subprocess
import tempfile
from pathlib import Path

from partition_fixture import partition, checksum, make_ext4, make_ntfs, run, sparse_image


def invoke(binary, action, source, uuid, origin=None, target=None, allow_loss=False):
    route = [] if action == "recover" else [origin, target, "yes" if allow_loss else "no"]
    return subprocess.run(
        [binary, "--worker", action, source, uuid, *route],
        capture_output=True, timeout=120,
    )


def check_partitions(root, binary):
    root.mkdir()
    tree = root / "tree"
    tree.mkdir()
    payload = b"desktop partition fixture" * 512
    (tree / "payload").write_bytes(payload)
    sources = {kind: root / f"source.{kind}.img" for kind in ("ext4", "ntfs", "btrfs")}
    make_ext4(sources["ext4"], tree, 256, minimum_inodes=32768)
    make_ntfs(sources["ntfs"], root / "ntfs-prepare", {"payload": payload}, mib=256)
    sparse_image(sources["btrfs"], 256)
    run("mkfs.btrfs", "-q", "-K", "--mixed", "-r", tree, sources["btrfs"])

    image = sources["ext4"]
    before = checksum(image)
    rejected = invoke(binary, "convert", image, "11111111-1111-1111-1111-111111111111", "ext4", "ntfs")
    assert rejected.returncode and b"requires a GPT partition device" in rejected.stderr
    assert checksum(image) == before
    removed_flag = subprocess.run([binary, "--image", image], capture_output=True, timeout=10)
    assert removed_flag.returncode and b"--partition" in removed_flag.stderr

    for origin, source in sources.items():
        for target in (kind for kind in sources if kind != origin):
            fixture = root / f"{origin}-{target}"
            fixture.mkdir()
            with partition(fixture, sector_size=512, partition_mib=640) as (disk, device):
                run("udevadm", "wait", "--timeout=15", device)
                run("dd", f"if={source}", f"of={device}", "bs=1M", "conv=fsync", "status=none")
                before = checksum(disk)
                uuid = run("lsblk", "-ndo", "PARTUUID", device).decode().strip()
                stale = invoke(binary, "check", device, "wrong", origin, target,
                               allow_loss=origin == "ntfs")
                assert stale.returncode and b"partition identity changed" in stale.stderr

                result = invoke(binary, "check", device, uuid, origin, target,
                                allow_loss=origin == "ntfs")
                assert result.returncode == 0, result.stderr
                assert checksum(disk) == before
                table = run("sfdisk", "--dump", disk)
                result = invoke(binary, "convert", device, uuid, origin, target,
                                allow_loss=origin == "ntfs")
                assert result.returncode == 0, result.stderr
                stages = [line.split()[-1] for line in result.stderr.splitlines()
                          if line.startswith(b"FSCONVERTER_STAGE ")]
                assert stages == [b"check", b"prepare", b"convert", b"verify", b"publish"], stages
                assert run("sfdisk", "--dump", disk) == table
                if target == "ntfs":
                    assert run("ntfscat", device, "/payload") == payload
                elif target == "ext4":
                    assert run("debugfs", "-R", "cat /payload", device) == payload
                else:
                    output = fixture / "restored"
                    output.mkdir()
                    run("btrfs", "restore", device, output)
                    assert (output / "payload").read_bytes() == payload

                recovered = invoke(binary, "recover", device, uuid)
                assert recovered.returncode == 0, recovered.stderr
                assert b"No interrupted conversion" in recovered.stdout
                print(f"{origin} to {target}: partition worker verified bytes and unchanged GPT")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="fsconverter-gui-worker-") as directory:
        check_partitions(Path(directory) / "partitions", args.binary.resolve())
