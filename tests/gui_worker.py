#!/usr/bin/env python3
"""Check the desktop worker on disposable images without a display server."""

import argparse
import subprocess
import tempfile
from pathlib import Path

from btrfs_roundtrip import mount
from partition_preview import partition
from stress import checksum, make_ext4, make_ntfs, run, sparse_image


def fingerprint(path):
    info = path.stat()
    modified_seconds, modified_nanos = divmod(info.st_mtime_ns, 10**9)
    changed_seconds, changed_nanos = divmod(info.st_ctime_ns, 10**9)
    return ":".join(str(field) for field in (
        info.st_dev, info.st_ino, info.st_size,
        modified_seconds, modified_nanos, changed_seconds, changed_nanos,
    ))


def invoke(binary, action, source, origin, target, output="", allow_loss=False, identity=None):
    return subprocess.run(
        [binary, "--worker", action, source, origin, target, identity or fingerprint(source),
         output, "no", "yes" if allow_loss else "no"],
        capture_output=True, timeout=120,
    )


def check_routes(root, binary):
    root.mkdir()
    tree = root / "tree"
    tree.mkdir()
    payload = b"desktop conversion fixture"
    (tree / "payload").write_bytes(payload)

    sources = {kind: root / f"source.{kind}.img" for kind in ("ext4", "ntfs", "btrfs")}
    make_ext4(sources["ext4"], tree, 256)
    make_ntfs(sources["ntfs"], root / "ntfs-prepare", {"payload": payload})
    sparse_image(sources["btrfs"], 256)
    run("mkfs.btrfs", "-q", "-K", "-r", tree, sources["btrfs"])

    for origin, base in sources.items():
        for target in (kind for kind in sources if kind != origin):
            source = root / f"{origin}-to-{target}.img"
            run("cp", "--sparse=always", base, source)
            before = checksum(source)
            separate = (origin, target) == ("ntfs", "ext4")
            output = root / "new.ext4.img" if separate else ""
            allow_loss = (origin, target) == ("ntfs", "btrfs")
            checked = invoke(binary, "check", source, origin, target, output, allow_loss)
            assert checked.returncode == 0, checked.stderr
            assert checksum(source) == before
            if separate:
                assert not output.exists()

            converted = invoke(binary, "convert", source, origin, target, output, allow_loss)
            assert converted.returncode == 0, converted.stderr
            stages = [line.split()[-1] for line in converted.stderr.splitlines()
                      if line.startswith(b"FSCONVERTER_STAGE ")]
            assert stages == [b"check", b"prepare", b"convert", b"verify", b"publish"], stages
            destination = output if separate else source
            if separate:
                assert checksum(source) == before
            if target == "ntfs":
                assert run("ntfscat", destination, "/payload") == payload
            else:
                with mount(root / f"check-{origin}-{target}", destination, target) as volume:
                    assert (volume / "payload").read_bytes() == payload
            print(f"{origin} to {target}: preflight, five progress stages, and file contents passed")

    stale = invoke(binary, "convert", sources["ext4"], "ext4", "ntfs", identity="stale")
    assert stale.returncode and b"FSCONVERTER_ERROR FS-INPUT Image changed" in stale.stderr
    non_file = invoke(binary, "convert", Path("/dev/null"), "ext4", "ntfs")
    assert non_file.returncode and b"FSCONVERTER_ERROR FS-INPUT Choose a regular" in non_file.stderr


def check_partitions(root, binary):
    root.mkdir()
    tree = root / "tree"
    tree.mkdir()
    payload = b"desktop partition fixture"
    (tree / "payload").write_bytes(payload)
    sources = {kind: root / f"source.{kind}.img" for kind in ("ext4", "ntfs", "btrfs")}
    make_ext4(sources["ext4"], tree, 128)
    make_ntfs(sources["ntfs"], root / "ntfs-prepare", {"payload": payload})
    sparse_image(sources["btrfs"], 128)
    run("mkfs.btrfs", "-q", "-K", "--mixed", "-r", tree, sources["btrfs"])

    for origin, source in sources.items():
        for target in (kind for kind in sources if kind != origin):
            fixture = root / f"{origin}-{target}"
            fixture.mkdir()
            with partition(fixture, sector_size=512, partition_mib=256) as (disk, device):
                run("udevadm", "wait", "--timeout=15", device)
                run("dd", f"if={source}", f"of={device}", "bs=1M", "conv=fsync", "status=none")
                before = checksum(disk)
                uuid = run("lsblk", "-ndo", "PARTUUID", device).decode().strip()
                identity = f"partition:{uuid}"
                stale = invoke(binary, "check", device, origin, target,
                               allow_loss=origin == "ntfs", identity="partition:wrong")
                assert stale.returncode and b"partition identity changed" in stale.stderr

                result = invoke(binary, "check", device, origin, target,
                                allow_loss=origin == "ntfs", identity=identity)
                assert result.returncode == 0, result.stderr
                assert checksum(disk) == before
                table = run("sfdisk", "--dump", disk)
                result = invoke(binary, "convert", device, origin, target,
                                allow_loss=origin == "ntfs", identity=identity)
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

                recovered = invoke(binary, "recover", device, "", "", identity=identity)
                assert recovered.returncode == 0, recovered.stderr
                assert b"No interrupted conversion" in recovered.stdout
                print(f"{origin} to {target}: partition worker verified bytes and unchanged GPT")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="fsconverter-gui-worker-") as directory:
        check_routes(Path(directory) / "images", args.binary.resolve())
        check_partitions(Path(directory) / "partitions", args.binary.resolve())
