#!/usr/bin/env python3
"""Verify NTFS SID mapping and POSIX ACL projection on disposable GPT partitions."""

import argparse
import hashlib
import os
import tempfile
from pathlib import Path

from partition_fixture import expect_error, partition, run, sparse_image

MIB = 1024**2
PAYLOAD = b"Windows ACL projection fixture" * 4096
SID_PREFIX = "S-1-5-21-1200000000-1200000001-1200000002"
MAPPINGS = [
    ("0:0", "S-1-5-32-544"),
    ("1001:1001", f"{SID_PREFIX}-1001"),
    ("1002:", f"{SID_PREFIX}-1002"),
    (":1005", f"{SID_PREFIX}-1005"),
    ("0:0", "S-1-5-18"),
    (":1003", "S-1-5-11"),
    (":1004", "S-1-5-32-545"),
]
STREAMS = {
    (Path("shared"), "directory note"): b"directory stream",
    (Path("shared/payload"), "Zone.Identifier"): b"[ZoneTransfer]\r\nZoneId=3\r\n",
    (Path("shared/payload"), "opaque"): b"\x00\xff\x08",
    (Path("shared/payload"), "empty"): b"",
}


def write_mapping(path, excluded=None):
    path.write_text(
        "".join(f"{ids.strip()}:{sid}\n" for ids, sid in MAPPINGS if sid != excluded),
        encoding="ascii",
    )


def original_descriptor(path):
    # getfattr retries when a driver needs a larger read buffer for $Secure data.
    encoded = run("getfattr", "--only-values", "-h", "-n", "system.ntfs_acl", path)
    assert encoded[:1] == b"\x01"
    return encoded


def source_prefix(disk):
    digest = hashlib.sha256()
    with disk.open("rb") as file:
        file.seek(MIB)
        for _ in range(256):
            digest.update(file.read(MIB))
    return digest.digest()


def seed(root, mount, mapping):
    volume = root / "source.ntfs"
    sparse_image(volume, 256)
    run("mkntfs", "-FQq", "-p", "2048", volume)
    run("ntfs-3g", "-o", f"acl,usermapping={mapping},streams_interface=xattr", volume, mount)
    try:
        directory = mount / "shared"
        directory.mkdir()
        file = directory / "payload"
        file.write_bytes(PAYLOAD)
        os.chown(file, 1001, 1001)
        run("setfacl", "-m", "u:1002:r--,g:1005:r--,o::---", file)
        run("setfacl", "-m", "d:u:1002:r-x,d:o::---", directory)
        os.link(file, directory / "alias")
    finally:
        run("fusermount3", "-u", mount)
    run("ntfs-3g", "-o", f"ro,acl,usermapping={mapping},streams_interface=xattr", volume, mount)
    try:
        entries = {}
        for relative in (Path("."), Path("shared"), Path("shared/payload")):
            source = mount / relative
            entries[relative] = (run("getfacl", "-cn", source), original_descriptor(source))
        assert b"user:1002:r--" in entries[Path("shared/payload")][0]
        assert b"group:1005:r--" in entries[Path("shared/payload")][0]
        assert b"default:user:1002:r-x" in entries[Path("shared")][0]
        return volume, entries
    finally:
        run("fusermount3", "-u", mount)


def exercise(root, binary, backend_flags=()):
    mapping = root / "UserMapping"
    incomplete = root / "IncompleteMapping"
    write_mapping(mapping)
    write_mapping(incomplete, f"{SID_PREFIX}-1002")
    mount = root / "mounted"
    mount.mkdir()
    volume, entries = seed(root, mount, mapping)

    for destination in ("ext4", "btrfs"):
        fixture = root / destination
        fixture.mkdir()
        flags = ("--allow-lossy-metadata", "--ntfs-user-map", mapping, *backend_flags)
        with partition(fixture, 512, 640) as (disk, device):
            if Path("/run/udev/control").exists():
                run("udevadm", "wait", "--timeout=15", device)
            run("dd", f"if={volume}", f"of={device}", "bs=4M", "conv=fsync", "status=none")
            table = run("sfdisk", "--dump", disk)
            before = source_prefix(disk)
            command = (binary, "convert", device, "ntfs", destination, "--commit")
            expect_error(*command, *backend_flags, "--ntfs-user-map", mapping, message=b"accept the projection")
            expect_error(*command, *backend_flags, "--allow-lossy-metadata", "--ntfs-user-map", incomplete,
                         message=b"unmapped Windows SID")
            assert b"Staging discarded" in run(binary, "recover", device)
            assert source_prefix(disk) == before

            run(binary, "preflight", device, "ntfs", destination, *flags)
            run(*command, *flags)
            if destination == "ext4":
                run("e2fsck", "-fn", device)
                options = "ro,noload"
            else:
                run("btrfs", "check", "--readonly", "--check-data-csum", device)
                options = "ro,rescue=nologreplay"
            run("mount", "-t", destination, "-o", f"{options},nodev,nosuid,noexec", device, mount)
            try:
                for relative, (acl, descriptor) in entries.items():
                    target = mount / relative
                    assert run("getfacl", "-cn", target) == acl, relative
                    assert os.getxattr(target, "trusted.fsconverter.ntfs_acl") == descriptor, relative
                file = mount / "shared/payload"
                stat = file.stat()
                assert (stat.st_uid, stat.st_gid) == (1001, 1001)
                assert stat.st_ino == (mount / "shared/alias").stat().st_ino
                assert file.read_bytes() == PAYLOAD
            finally:
                run("umount", mount)
            assert run("sfdisk", "--dump", disk) == table
            print(f"NTFS to {destination}: mapped IDs, ACLs, original descriptors and hard link verified")

    flags = ("--allow-lossy-metadata", "--ntfs-user-map", mapping, *backend_flags)
    run("ntfs-3g", "-o", f"acl,usermapping={mapping},streams_interface=xattr", volume, mount)
    try:
        for (relative, name), value in STREAMS.items():
            os.setxattr(mount / relative, f"user.{name}", value)
    finally:
        run("fusermount3", "-u", mount)
    fixture = root / "stream"
    fixture.mkdir()
    with partition(fixture, 512, 640) as (disk, device):
        if Path("/run/udev/control").exists():
            run("udevadm", "wait", "--timeout=15", device)
        run("dd", f"if={volume}", f"of={device}", "bs=4M", "conv=fsync", "status=none")
        before = source_prefix(disk)
        expect_error(binary, "convert", device, "ntfs", "ext4", "--commit", *flags,
                     message=b"alternate NTFS data streams cannot retain their disk locations")
        assert b"Staging discarded" in run(binary, "recover", device)
        assert source_prefix(disk) == before
        print("Named NTFS data streams refused before merge")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="fsconverter-partition-acl-") as scratch:
        exercise(Path(scratch), args.binary.resolve())
