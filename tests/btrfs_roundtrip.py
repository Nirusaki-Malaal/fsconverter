#!/usr/bin/env python3
"""Exercise the four Btrfs routes on disposable images with Linux loop devices."""

import argparse
from contextlib import contextmanager
import os
import re
import subprocess
import shutil
import struct
import time
from pathlib import Path
import tempfile

from stress import (
    checksum, expect_error, gate_tool, make_ext4, make_ntfs, run, spawn,
    sparse_image, stop, wait_ready,
)


@contextmanager
def mount(root, image, fs, writable=False):
    root.mkdir()
    options = ["loop", "nodev", "nosuid", "noexec", "rw" if writable else "ro"]
    if fs == "btrfs" and not writable:
        options.append("rescue=nologreplay")
    run("mount", "-t", fs, "-o", ",".join(options), image, root)
    try:
        yield root
    finally:
        run("umount", root)
        # Loop autoclear may finish shortly after umount returns.
        deadline = time.monotonic() + 2
        while run("losetup", "-j", image).strip():
            assert time.monotonic() < deadline, f"loop device still attached to {image}"
            time.sleep(0.01)


def convert(bin, source, kind, *options):
    return run(bin, source, "--to", kind, "--commit", *options)


def assert_regular_tree(folder, count, payload):
    assert (folder / "payload").read_bytes() == payload
    assert (folder / "alias").stat().st_ino == (folder / "payload").stat().st_ino
    assert len(list((folder / "bulk").iterdir())) == count
    for entry in (folder / "bulk").iterdir():
        index = int(entry.name)
        assert entry.read_bytes() == index.to_bytes(4, "little")
    with (folder / "sparse").open("rb") as image:
        assert image.read(4) == b"head"
        image.seek(192 * 1024**2)
        assert image.read() == b"tail"
    assert (folder / "sparse").stat().st_blocks < 256


def ext4_round_trip(root, binary, count):
    tree = root / "source-tree"
    tree.mkdir()
    (tree / "bulk").mkdir()
    for index in range(count):
        (tree / "bulk" / str(index)).write_bytes(index.to_bytes(4, "little"))
    (tree / "payload").write_bytes(b"original")
    os.link(tree / "payload", tree / "alias")
    (tree / "symlink").symlink_to("payload")
    os.setxattr(tree / "payload", "user.converter", b"persist")
    run("setfacl", "-m", "u:12345:r--", tree / "payload")
    with (tree / "sparse").open("wb") as file:
        file.write(b"head")
        file.seek(192 * 1024**2)
        file.write(b"tail")

    image = root / "linux.img"
    make_ext4(image, tree, 512, count + 2048, copy_xattrs=True)
    future = 2_300_000_000
    nanos = 123_456_700
    run("debugfs", "-w", "-R", f"set_inode_field /payload mtime @{future}", image)
    run("debugfs", "-w", "-R", f"set_inode_field /payload mtime_extra {(nanos << 2) | 1}", image)
    inode = image.stat().st_ino
    before = checksum(image)
    run(binary, image, "--to", "btrfs")
    assert checksum(image) == before
    convert(binary, image, "btrfs", "--label", "pipeline")
    assert image.stat().st_ino != inode
    with mount(root / "btrfs", image, "btrfs", writable=True) as dest:
        assert_regular_tree(dest, count, b"original")
        assert not (dest / "ext2_saved").exists()
        assert (dest / "symlink").readlink() == Path("payload")
        assert os.getxattr(dest / "payload", "user.converter") == b"persist"
        assert b"user:12345:r--" in run("getfacl", "-n", dest / "payload")
        assert (dest / "payload").stat().st_mtime_ns == future * 10**9 + nanos
        path = dest / "payload"
        path.write_bytes(b"changed while on Btrfs")
        os.utime(path, ns=(path.stat().st_atime_ns, future * 10**9 + nanos + 100))

    before = checksum(image)
    for flags in ((), ("--commit",)):
        expect_error(binary, image, "--to", "ntfs", *flags, message=b"would omit 1 symlinks")
    assert checksum(image) == before
    expect_error(binary, image, "--to", "ntfs", "--commit", "--allow-skipped", message=b"non-default POSIX")
    assert checksum(image) == before

    for_ntfs = root / "to-ntfs.img"
    run("cp", "--sparse=always", image, for_ntfs)
    convert(binary, for_ntfs, "ntfs", "--allow-skipped", "--allow-lossy-metadata")
    assert run("ntfscat", for_ntfs, "/payload") == b"changed while on Btrfs"

    convert(binary, image, "ext4")
    assert run("blkid", "-p", "-s", "LABEL", "-o", "value", image).strip() == b"pipeline"
    with mount(root / "ext4", image, "ext4") as dest:
        assert_regular_tree(dest, count, b"changed while on Btrfs")
        assert (dest / "symlink").readlink() == Path("payload")
        assert os.getxattr(dest / "payload", "user.converter") == b"persist"
        assert b"user:12345:r--" in run("getfacl", "-n", dest / "payload")
        assert (dest / "payload").stat().st_mtime_ns == future * 10**9 + nanos + 100
    print(f"Verified Linux round trip and Btrfs-to-NTFS with {count:,} entries", flush=True)


def ntfs_cases(root, binary):
    image = root / "windows.img"
    make_ntfs(image, root / "ntfs-prepare", {"lost+found": b"ordinary file", "Case": b"upper", "case": b"lower", "a:b": b"colon"})
    before = checksum(image)
    for flags in ((), ("--commit",)):
        expect_error(binary, image, "--to", "btrfs", *flags, message=b"assigns new creation timestamps")
    assert checksum(image) == before
    run(binary, image, "--to", "btrfs", "--allow-lossy-metadata")
    convert(binary, image, "btrfs", "--allow-lossy-metadata")
    with mount(root / "windows-to-btrfs", image, "btrfs") as dest:
        for name, expected in (("lost+found", b"ordinary file"), ("Case", b"upper"), ("case", b"lower"), ("a:b", b"colon")):
            assert (dest / name).read_bytes() == expected

    streams = root / "streams.img"
    make_ntfs(streams, root / "streams-prepare", {"normal": b"data", "normal:extra": b"stream"}, streams=True)
    before = checksum(streams)
    for flags in ((), ("--commit",)):
        expect_error(binary, streams, "--to", "btrfs", *flags, message=b"alternate NTFS data streams")
    assert checksum(streams) == before

    custom = root / "native-ea.img"
    make_ntfs(custom, root / "ea-format", {"payload": b"data"})
    ea_mount = root / "ea-mount"
    ea_mount.mkdir()
    run("ntfs-3g", custom, ea_mount)
    try:
        name, value = b"CustomEA", b"kept"
        length = (8 + len(name) + 1 + len(value) + 3) & ~3
        encoded = struct.pack("<IBBH", length, 0, len(name), len(value)) + name + bytes(1) + value
        os.setxattr(ea_mount / "payload", "system.ntfs_ea", encoded.ljust(length, bytes(1)))
    finally:
        run("fusermount3", "-u", ea_mount)
    before = checksum(custom)
    expect_error(binary, custom, "--to", "btrfs", "--commit", message=b"native NTFS extended attributes")
    assert checksum(custom) == before

    mapped = root / "mapped.img"
    make_ntfs(mapped, root / "mapped-format", {"payload": b"data"})
    mapping = root / "UserMapping"
    mapping.write_text("12345:12345:S-1-5-21-314159265-589793238-462643383-1001\n")
    owner_mount = root / "owner-mount"
    owner_mount.mkdir()
    run("ntfs-3g", "-o", f"permissions,usermapping={mapping}", mapped, owner_mount)
    try:
        regular = owner_mount / "payload"
        os.chown(regular, 12345, 12345)
        regular.chmod(0o750)
    finally:
        run("fusermount3", "-u", owner_mount)
    convert(binary, mapped, "btrfs", "--allow-lossy-metadata", "--user-mapping", mapping)
    with mount(root / "owner-dest", mapped, "btrfs") as dest:
        stat = (dest / "payload").stat()
        assert (stat.st_uid, stat.st_gid, stat.st_mode & 0o777) == (12345, 12345, 0o750)

    snapshot = root / "snapshot.img"
    run("cp", "--sparse=always", image, snapshot)
    with mount(root / "snapshot-mount", snapshot, "btrfs", writable=True) as dest:
        run("btrfs", "subvolume", "create", dest / "child")
    before = checksum(snapshot)
    expect_error(binary, snapshot, "--to", "ext4", "--commit", message=b"snapshots or subvolumes")
    assert checksum(snapshot) == before

    first = root / "raid-first.img"
    second = root / "raid-second.img"
    for path in (first, second):
        sparse_image(path, 256)
    run("mkfs.btrfs", "-q", "-K", "-d", "raid1", "-m", "raid1", first, second)
    before = checksum(first)
    expect_error(binary, first, "--to", "ext4", "--commit", message=b"single-device")
    assert checksum(first) == before
    print("Verified case-sensitive NTFS extraction and refusal of streams, subvolumes, and multi-device images", flush=True)


def ntfs_to_btrfs_timestamps(root, binary):
    image = root / "ntfs-times.img"
    make_ntfs(image, root / "ntfs-times-format", {"original": b"timestamp fixture"})
    mnt = root / "ntfs-times-source"
    mnt.mkdir()
    times = (1_700_000_000_123_456_700, 1_700_000_000_987_654_300)
    run("ntfs-3g", "-o", "special_files=interix", image, mnt)
    try:
        (mnt / "folder").mkdir()
        (mnt / "link").symlink_to("original")
        os.link(mnt / "original", mnt / "alias")
        for name in ("original", "folder", "link"):
            os.utime(mnt / name, ns=times, follow_symlinks=False)
            info = (mnt / name).lstat()
            assert (info.st_atime_ns, info.st_mtime_ns) == times
    finally:
        run("fusermount3", "-u", mnt)
    convert(binary, image, "btrfs", "--allow-lossy-metadata")
    with mount(root / "ntfs-times-destination", image, "btrfs") as dest:
        for name in ("original", "alias", "folder", "link"):
            info = (dest / name).lstat()
            assert (info.st_atime_ns, info.st_mtime_ns) == times
        assert (dest / "original").stat().st_ino == (dest / "alias").stat().st_ino
        assert (dest / "link").readlink() == Path("original")
    print("Verified NTFS access and modification time precision on Btrfs", flush=True)


def ntfs_dos_attributes(root, binary):
    source = root / "dos-attributes.img"
    make_ntfs(source, root / "dos-format", {"report": b"read-only payload"})
    point = root / "dos-source"
    point.mkdir()
    run("ntfs-3g", source, point)
    try:
        (point / "folder").mkdir()
        os.link(point / "report", point / "alias")
        os.setxattr(point / "report", "system.ntfs_attrib", struct.pack("<I", 0x27))
        os.setxattr(point / "folder", "system.ntfs_attrib", struct.pack("<I", 0x16))
    finally:
        run("fusermount3", "-u", point)

    forward = binary.with_name("ext4-to-ntfs")
    reverse = binary.with_name("ntfs-to-ext4")
    for kind in ("ext4", "btrfs"):
        image = root / f"dos-{kind}.img"
        if kind == "ext4":
            run(reverse, "--verify-data", source, image)
        else:
            run("cp", "--sparse=always", source, image)
            convert(binary, image, "btrfs", "--allow-lossy-metadata")
        with mount(root / f"dos-{kind}-check", image, kind) as dest:
            assert (dest / "report").read_bytes() == b"read-only payload"
            assert (dest / "report").stat().st_mode & 0o222 == 0
            assert (dest / "report").stat().st_ino == (dest / "alias").stat().st_ino
            assert os.getxattr(dest / "alias", "user.ntfs.dos_attributes") == b"00000007"
            assert os.getxattr(dest / "folder", "user.ntfs.dos_attributes") == b"00000006"
        if kind == "ext4":
            run(forward, image, "--commit", "--allow-lossy-metadata", "--verify-data")
        else:
            convert(binary, image, "ntfs", "--allow-lossy-metadata")
        # Check the actual Windows-facing flags after the round trip.
        result = root / f"dos-{kind}-ntfs"
        result.mkdir()
        run("ntfs-3g", "-o", "ro", image, result)
        try:
            for name, expected in (("report", 7), ("alias", 7), ("folder", 6)):
                assert struct.unpack("<I", os.getxattr(result / name, "system.ntfs_attrib"))[0] & 7 == expected
        finally:
            run("fusermount3", "-u", result)
    # A 128-byte inode has no in-inode xattr area. The NTFS writer
    # must also recover the marker from an external ext4 xattr block.
    external = root / "dos-external-xattr.img"
    sparse_image(external, 128)
    run("mkfs.ext4", "-q", "-b", "4096", "-I", "128", external)
    with mount(root / "dos-external-source", external, "ext4", writable=True) as dest:
        path = dest / "external"
        path.write_bytes(b"external xattr")
        os.setxattr(path, "user.ntfs.dos_attributes", b"00000007")
    run(forward, external, "--commit", "--allow-lossy-metadata", "--verify-data")
    print("Verified DOS attributes and read-only modes through both NTFS round trips", flush=True)


def preserve_protection_and_empty_directory(root, binary):
    tree = root / "protection-tree"
    tree.mkdir()
    (tree / "lost+found").mkdir(mode=0o700)
    (tree / "immutable").write_bytes(b"keep this protection")
    (tree / "append-only").write_bytes(b"allow only appends")
    image = root / "protection.img"
    sparse_image(image, 256)
    run("mkfs.btrfs", "-q", "-K", "-r", tree, image)
    with mount(root / "protection-source", image, "btrfs", writable=True) as dest:
        run("chattr", "+iAd", dest / "immutable")
        run("chattr", "+Ad", dest / "lost+found")
        run("chattr", "+a", dest / "append-only")

    for_ntfs = root / "protection-to-ntfs.img"
    run("cp", "--sparse=always", image, for_ntfs)
    before = checksum(for_ntfs)
    expect_error(binary, for_ntfs, "--to", "ntfs", "--commit", message=b"inode protection flags")
    assert checksum(for_ntfs) == before
    convert(binary, for_ntfs, "ntfs", "--allow-lossy-metadata")
    assert b"lost+found" in run("ntfsls", for_ntfs).splitlines()

    convert(binary, image, "ext4")
    with mount(root / "protection-destination", image, "ext4") as dest:
        assert set(b"iAd") <= set(run("lsattr", "-d", dest / "immutable").split()[0])
        assert set(b"Ad") <= set(run("lsattr", "-d", dest / "lost+found").split()[0])
        assert b"a" in run("lsattr", "-d", dest / "append-only").split()[0]
        assert (dest / "lost+found").is_dir()
        assert not list((dest / "lost+found").iterdir())
    print("Verified inode protection and intentional empty lost+found preservation", flush=True)


def metadata_behavior(root, binary):
    ext4 = root / "casefold.img"
    sparse_image(ext4, 256)
    run("mkfs.ext4", "-q", "-b", "4096", "-O", "casefold", ext4)
    with mount(root / "casefold-source", ext4, "ext4", writable=True) as src:
        folder = src / "folded"
        folder.mkdir()
        run("chattr", "+F", folder)
        (folder / "Example").write_bytes(b"lookup")
        assert (folder / "example").read_bytes() == b"lookup"
    before = checksum(ext4)
    for flags in ((), ("--commit", "--allow-lossy-metadata")):
        expect_error(binary, ext4, "--to", "btrfs", *flags, message=b"casefolded ext4 directory")
    assert checksum(ext4) == before

    journaled = root / "journal-data.img"
    sparse_image(journaled, 256)
    run("mkfs.ext4", "-q", "-b", "4096", journaled)
    with mount(root / "journal-data-source", journaled, "ext4", writable=True) as src:
        (src / "payload").write_bytes(b"journaled")
        run("chattr", "+j", src / "payload")
    before = checksum(journaled)
    for flags in ((), ("--commit",)):
        expect_error(binary, journaled, "--to", "btrfs", *flags, message=b"journal-data flag")
    forward = binary.with_name("ext4-to-ntfs")
    expect_error(forward, journaled, "--commit", message=b"inode protection flags")
    assert checksum(journaled) == before
    journal_ntfs = root / "journal-data-ntfs.img"
    run("cp", "--sparse=always", journaled, journal_ntfs)
    run(forward, journal_ntfs, "--commit", "--allow-lossy-metadata", "--verify-data")
    assert run("ntfscat", journal_ntfs, "/payload") == b"journaled"
    convert(binary, journaled, "btrfs", "--allow-lossy-metadata")
    with mount(root / "journal-data-dest", journaled, "btrfs") as dest:
        assert (dest / "payload").read_bytes() == b"journaled"

    btrfs = root / "flags-and-times.img"
    sparse_image(btrfs, 256)
    run("mkfs.btrfs", "-q", "-K", btrfs)
    names = [".", "sync", "nocow", "alias", "link", "subdir"]
    with mount(root / "flags-source", btrfs, "btrfs", writable=True) as src:
        (src / "sync").write_bytes(b"sync")
        (src / "nocow").touch()
        run("chattr", "+C", src / "nocow")
        (src / "nocow").write_bytes(b"nocow")
        run("chattr", "+S", src / "sync")
        os.link(src / "sync", src / "alias")
        (src / "link").symlink_to("missing")
        (src / "subdir").mkdir()
        os.utime(src / "sync", ns=(1_700_000_000_123_456_789, 1_700_000_000_987_654_321))
        os.utime(src / "link", ns=(1_700_000_000_987_654_321, 1_700_000_000_123_456_789),
                 follow_symlinks=False)
    with mount(root / "flags-source-check", btrfs, "btrfs") as src:
        created = {name: run("stat", "-c", "%w", src / name) for name in names}
        all_times = {name: run("stat", "-c", "%w %x %y %z", src / name) for name in names}

    for kind in ("ext4", "ntfs"):
        before = checksum(btrfs)
        for flags in ((), ("--commit",)):
            skip_consent = ("--allow-skipped",) if kind == "ntfs" else ()
            expect_error(binary, btrfs, "--to", kind, *skip_consent, *flags,
                         message=b"no-copy-on-write flag")
        assert checksum(btrfs) == before
    ntfs = root / "flags-ntfs.img"
    run("cp", "--sparse=always", btrfs, ntfs)
    with mount(root / "sync-only", ntfs, "btrfs", writable=True) as src:
        (src / "nocow").unlink()
    before = checksum(ntfs)
    expect_error(binary, ntfs, "--to", "ntfs", "--commit", "--allow-skipped", message=b"inode protection flags")
    assert checksum(ntfs) == before
    convert(binary, ntfs, "ntfs", "--allow-skipped", "--allow-lossy-metadata")
    assert run("ntfscat", ntfs, "/sync") == b"sync"
    ntfs_restored = root / "flags-ntfs-restored.img"
    run(binary.with_name("ntfs-to-ext4"), "--verify-data", ntfs, ntfs_restored)
    with mount(root / "flags-ntfs-creation", ntfs_restored, "ext4") as dest:
        expected_birth = re.sub(rb"(\.\d{7})\d{2}( )", rb"\g<1>00\2", created["sync"])
        assert run("stat", "-c", "%w", dest / "sync") == expected_birth

    convert(binary, btrfs, "ext4", "--allow-lossy-metadata")
    with mount(root / "flags-dest", btrfs, "ext4") as dest:
        assert b"S" in run("lsattr", dest / "sync").split()[0]
        assert {name: run("stat", "-c", "%w %x %y %z", dest / name) for name in names} == all_times
        assert (dest / "link").readlink() == Path("missing")
        assert (dest / "sync").stat().st_ino == (dest / "alias").stat().st_ino
    # Keep +S as the only source of metadata loss in this forward test.
    with mount(root / "flags-cleanup", btrfs, "ext4", writable=True) as dest:
        (dest / "link").unlink()
    before = checksum(btrfs)
    forward = binary.with_name("ext4-to-ntfs")
    expect_error(forward, btrfs, "--commit", message=b"1 inodes have extended attributes or non-default")
    assert checksum(btrfs) == before
    run(forward, btrfs, "--commit", "--allow-lossy-metadata", "--verify-data")
    print("Verified casefold refusal, inode flags, and exact creation times", flush=True)


def project_and_directory_sync(root, binary):
    forward = binary.with_name("ext4-to-ntfs")
    project = root / "project-features.img"
    sparse_image(project, 256)
    run("mkfs.ext4", "-q", "-b", "4096", "-O", "project,quota", project)
    with mount(root / "project-source", project, "ext4", writable=True) as src:
        folder = src / "project"
        folder.mkdir()
        run("chattr", "-p", "1234", "+P", folder)
        (folder / "payload").write_bytes(b"project data")
        assert run("lsattr", "-pd", folder / "payload").split()[0] == b"1234"
    before = checksum(project)
    for commit in ((), ("--commit",)):
        expect_error(binary, project, "--to", "btrfs", *commit, message=b"ext4 project IDs")
    expect_error(forward, project, "--commit", message=b"ext4 project IDs")
    assert checksum(project) == before
    project_ntfs = root / "project-ntfs.img"
    run("cp", "--sparse=always", project, project_ntfs)
    run(forward, project_ntfs, "--commit", "--allow-lossy-metadata", "--verify-data")
    assert run("ntfscat", project_ntfs, "/project/payload") == b"project data"
    convert(binary, project, "btrfs", "--allow-lossy-metadata")
    with mount(root / "project-dest", project, "btrfs") as dest:
        assert (dest / "project/payload").read_bytes() == b"project data"

    sync = root / "dirsync.img"
    sparse_image(sync, 256)
    run("mkfs.ext4", "-q", "-b", "4096", sync)
    with mount(root / "dirsync-source", sync, "ext4", writable=True) as src:
        (src / "sync").mkdir()
        run("chattr", "+D", src / "sync")
        (src / "sync/payload").write_bytes(b"sync directory")
    before = checksum(sync)
    expect_error(forward, sync, "--commit", message=b"inode protection flags")
    assert checksum(sync) == before
    convert(binary, sync, "btrfs")
    with mount(root / "dirsync-btrfs", sync, "btrfs") as dest:
        assert b"D" in run("lsattr", "-d", dest / "sync").split()[0]
    before = checksum(sync)
    for commit in ((), ("--commit",)):
        expect_error(binary, sync, "--to", "ntfs", *commit, message=b"directory synchronous-update flag")
    assert checksum(sync) == before
    sync_ntfs = root / "dirsync-ntfs.img"
    run("cp", "--sparse=always", sync, sync_ntfs)
    convert(binary, sync_ntfs, "ntfs", "--allow-lossy-metadata")
    assert run("ntfscat", sync_ntfs, "/sync/payload") == b"sync directory"
    convert(binary, sync, "ext4")
    with mount(root / "dirsync-ext4", sync, "ext4") as dest:
        assert b"D" in run("lsattr", "-d", dest / "sync").split()[0]
        assert (dest / "sync/payload").read_bytes() == b"sync directory"
    print("Verified project quota loss consent and directory synchronous-update flags", flush=True)


def verity_loss_guard(root, binary):
    enable = root / "enable-verity"
    run("cc", Path(__file__).with_name("enable_verity.c"), "-o", enable)
    for origin in ("ext4", "btrfs"):
        image = root / f"verity-{origin}.img"
        sparse_image(image, 256)
        if origin == "ext4":
            run("mkfs.ext4", "-q", "-b", "4096", "-O", "verity", image)
        else:
            run("mkfs.btrfs", "-q", "-K", image)
        with mount(root / f"verity-{origin}-source", image, origin, writable=True) as src:
            (src / "protected").write_bytes(b"integrity fixture" * 1024)
            proc = subprocess.run([enable, src / "protected"], capture_output=True)
            if proc.returncode == 77:
                print(f"Skipped fs-verity tests for {origin}: kernel support unavailable", flush=True)
                continue
            assert proc.returncode == 0, proc.stderr.decode()
            assert b"V" in run("lsattr", "-d", src / "protected").split()[0]

        other_linux = "ext4" if origin == "btrfs" else "btrfs"
        for dest in (other_linux, "ntfs"):
            target = root / f"verity-{origin}-{dest}.img"
            run("cp", "--sparse=always", image, target)
            before = checksum(target)
            if origin == "ext4" and dest == "ntfs":
                command = (binary.with_name("ext4-to-ntfs"), target, "--verify-data")
            else:
                command = (binary, target, "--to", dest)
                expect_error(*command, message=b"fs-verity integrity protection")
            expect_error(*command, "--commit", message=b"fs-verity integrity protection")
            assert checksum(target) == before
            run(*command, "--commit", "--allow-lossy-metadata")
            if dest == "ntfs":
                assert run("ntfscat", target, "/protected") == b"integrity fixture" * 1024
            else:
                with mount(root / f"verity-{origin}-{dest}", target, dest) as result:
                    assert (result / "protected").read_bytes() == b"integrity fixture" * 1024
                    assert b"V" not in run("lsattr", "-d", result / "protected").split()[0]
        print(f"Verified fs-verity loss consent and content read-back for {origin}", flush=True)


def btrfs_quota_and_compression(root, binary):
    payload = b"compressed or quota-controlled payload" * 32768
    for mode in ("qgroups", "squotas", "compression"):
        image = root / f"btrfs-{mode}.img"
        sparse_image(image, 256)
        run("mkfs.btrfs", "-q", "-K", image)
        with mount(root / f"btrfs-{mode}-source", image, "btrfs", writable=True) as src:
            path = src / "payload"
            if mode == "compression":
                path.touch()
                run("btrfs", "property", "set", path, "compression", "zstd")
                os.setxattr(path, "user.converter", b"keep ordinary xattrs")
                run("setfacl", "-m", "u:12345:r--", path)
                assert os.getxattr(path, "btrfs.compression") == b"zstd"
                error = b"Btrfs compression policy"
            else:
                opts = ("--simple",) if mode == "squotas" else ()
                run("btrfs", "quota", "enable", *opts, src)
                if mode == "qgroups":
                    run("btrfs", "quota", "rescan", "-w", src)
                run("btrfs", "qgroup", "limit", "16M", src)
                error = b"Btrfs quota configuration and limits"
            path.write_bytes(payload)

        for target in ("ext4", "ntfs"):
            copy = root / f"btrfs-{mode}-to-{target}.img"
            run("cp", "--sparse=always", image, copy)
            before = checksum(copy)
            for flags in ((), ("--commit",)):
                expect_error(binary, copy, "--to", target, *flags, message=error)
            assert checksum(copy) == before
            run(binary, copy, "--to", target, "--allow-lossy-metadata")
            convert(binary, copy, target, "--allow-lossy-metadata")
            if target == "ntfs":
                assert run("ntfscat", copy, "/payload") == payload
            else:
                with mount(root / f"btrfs-{mode}-dest", copy, "ext4") as dst:
                    path = dst / "payload"
                    assert path.read_bytes() == payload
                    if mode == "compression":
                        assert os.getxattr(path, "user.converter") == b"keep ordinary xattrs"
                        assert b"user:12345:r--" in run("getfacl", "-n", path)
                        assert "btrfs.compression" not in os.listxattr(path)
    print("Verified Btrfs qgroup and simple quota loss consent and compressed data copies", flush=True)


def btrfs_large_xattrs(root, binary):
    image = root / "large-xattrs.img"
    sparse_image(image, 256)
    run("mkfs.btrfs", "-q", "-K", "-n", "16384", image)
    attrs = {"user.large": bytes(range(256)) * 47}
    medium = {f"user.medium{i}": bytes([i]) * 1500 for i in range(4)}
    with mount(root / "large-xattrs-source", image, "btrfs", writable=True) as source:
        path = source / "payload"
        path.write_bytes(b"payload with attributes")
        for name, value in attrs.items():
            os.setxattr(path, name, value)
        os.link(path, source / "alias")
        run("setfacl", "-m", "u:12345:r--", path)
        run("chattr", "+i", path)
        (source / "medium").touch()
        for name, value in medium.items():
            os.setxattr(source / "medium", name, value)

    ntfs = root / "large-xattrs-ntfs.img"
    run("cp", "--sparse=always", image, ntfs)
    before = checksum(ntfs)
    expect_error(binary, ntfs, "--to", "ntfs", "--commit", message=b"extended attributes")
    assert checksum(ntfs) == before
    convert(binary, ntfs, "ntfs", "--allow-lossy-metadata")
    assert run("ntfscat", ntfs, "/payload") == b"payload with attributes"

    convert(binary, image, "ext4")
    with mount(root / "large-xattrs-ext4", image, "ext4") as dest:
        assert (dest / "payload").read_bytes() == b"payload with attributes"
        assert (dest / "payload").stat().st_ino == (dest / "alias").stat().st_ino
        assert {key: os.getxattr(dest / "alias", key) for key in attrs} == attrs
        assert {key: os.getxattr(dest / "medium", key) for key in medium} == medium
    convert(binary, image, "btrfs")
    with mount(root / "large-xattrs-btrfs", image, "btrfs") as dest:
        path = dest / "payload"
        assert path.read_bytes() == b"payload with attributes"
        assert path.stat().st_ino == (dest / "alias").stat().st_ino
        assert {key: os.getxattr(path, key) for key in attrs} == attrs
        assert {key: os.getxattr(dest / "medium", key) for key in medium} == medium
        assert b"user:12345:r--" in run("getfacl", "-n", path)
        assert b"i" in run("lsattr", "-d", path).split()[0]
    print("Verified large and aggregate xattrs through an ext4 and Btrfs round trip", flush=True)


def ext4_xattr_geometry(root, binary):
    image = root / "wide-xattr.img"
    sparse_image(image, 256)
    run("mkfs.ext4", "-q", "-b", "4096", "-O", "ea_inode", image)
    value = b"p" * 65000
    with mount(root / "wide-xattr-source", image, "ext4", writable=True) as src:
        (src / "payload").write_bytes(b"payload")
        os.setxattr(src / "payload", "user.wide", value)
        os.setxattr(src / "payload", "user.oversize", b"x" * 65536)
    before = checksum(image)
    for flags in ((), ("--commit",)):
        expect_error(binary, image, "--to", "btrfs", *flags, message=b"exceeds the maximum Btrfs metadata node size")
    assert checksum(image) == before

    with mount(root / "wide-xattr-remove", image, "ext4", writable=True) as src:
        os.removexattr(src / "payload", "user.oversize")
    run(binary, image, "--to", "btrfs")
    convert(binary, image, "btrfs")
    superblock = run("btrfs", "inspect-internal", "dump-super", image)
    assert any(line.split() == [b"nodesize", b"65536"] for line in superblock.splitlines())
    with mount(root / "wide-xattr-dest", image, "btrfs") as dest:
        assert (dest / "payload").read_bytes() == b"payload"
        assert os.getxattr(dest / "payload", "user.wide") == value
    collision = root / "packed-xattrs.img"
    sparse_image(collision, 256)
    run("mkfs.ext4", "-q", "-b", "4096", "-O", "ea_inode", collision)
    # These two names share a Btrfs item because their name hashes collide.
    packed = {
        "user.key-f3275432b73bd2fe": b"a" * 12000,
        "user.key-5f98c0318d899fb2": b"b" * 12000,
    }
    with mount(root / "packed-xattrs-source", collision, "ext4", writable=True) as src:
        (src / "payload").touch()
        for name, data in packed.items():
            os.setxattr(src / "payload", name, data)
    convert(binary, collision, "btrfs")
    superblock = run("btrfs", "inspect-internal", "dump-super", collision)
    assert any(line.split() == [b"nodesize", b"32768"] for line in superblock.splitlines())
    with mount(root / "packed-xattrs-dest", collision, "btrfs") as dest:
        assert {name: os.getxattr(dest / "payload", name) for name in packed} == packed
    print("Verified adaptive Btrfs node sizing and oversize xattr refusal", flush=True)


def ext4_small_blocks(root, binary):
    for block_size in (1024, 2048):
        image = root / f"ext4-blocks-{block_size}.img"
        sparse_image(image, 64)
        run("mkfs.ext4", "-q", "-b", str(block_size), "-L", "small-blocks", image)
        stamp = 1_700_000_000_000_123_456
        with mount(root / f"small-ext4-source-{block_size}", image, "ext4", writable=True) as src:
            path = src / "payload"
            path.write_bytes(b"small block")
            os.link(path, src / "alias")
            (src / "link").symlink_to("payload")
            (src / "ext2_saved").write_bytes(b"user file")
            os.setxattr(path, "user.small", b"attribute")
            run("setfacl", "-m", "u:12345:r--", path)
            run("fallocate", "-n", "-o", "8M", "-l", "1M", path)
            os.utime(path, ns=(stamp, stamp))
            run("chattr", "+i", path)

        before = checksum(image)
        for flags in ((), ("--commit",)):
            expect_error(binary, image, "--to", "btrfs", *flags, message=b"requires a staged file copy")
        assert checksum(image) == before
        run(binary, image, "--to", "btrfs", "--allow-lossy-metadata")
        convert(binary, image, "btrfs", "--allow-lossy-metadata")
        assert run("blkid", "-p", "-s", "LABEL", "-o", "value", image).strip() == b"small-blocks"
        with mount(root / f"small-btrfs-dest-{block_size}", image, "btrfs") as dest:
            path = dest / "payload"
            info = path.stat()
            assert info.st_size == len(b"small block")
            assert (info.st_atime_ns, info.st_mtime_ns) == (stamp, stamp)
            assert info.st_ino == (dest / "alias").stat().st_ino
            assert info.st_blocks >= 1024**2 // 512
            assert path.read_bytes() == b"small block"
            assert (dest / "link").readlink() == Path("payload")
            assert os.getxattr(path, "user.small") == b"attribute"
            assert b"user:12345:r--" in run("getfacl", "-n", path)
            assert b"i" in run("lsattr", "-d", path).split()[0]
            assert (dest / "ext2_saved").read_bytes() == b"user file"

    image = root / "ext4-unaligned-reservation.img"
    sparse_image(image, 64)
    run("mkfs.ext4", "-q", "-b", "1024", image)
    with mount(root / "unaligned-source", image, "ext4", writable=True) as src:
        (src / "reservation").touch()
        run("fallocate", "-n", "-o", "9K", "-l", "1K", src / "reservation")
    before = checksum(image)
    for flags in ((), ("--commit",)):
        expect_error(binary, image, "--to", "btrfs", "--allow-lossy-metadata", *flags,
                     message=b"not aligned to the 4096-byte Btrfs allocation unit")
    assert checksum(image) == before
    print("Verified staged conversion of 1 KiB and 2 KiB ext4 images", flush=True)


def ext4_copy_only_layouts(root, binary):
    for feature in ("bigalloc", "inline_data"):
        image = root / f"copy-layout-{feature}.img"
        sparse_image(image, 256)
        run("mkfs.ext4", "-q", "-b", "4096", "-O", feature, image)
        with mount(root / f"copy-layout-src-{feature}", image, "ext4", writable=True) as src:
            (src / "nested").mkdir()
            (src / "nested/file").write_bytes(b"small inline or clustered payload")
            os.link(src / "nested/file", src / "alias")
        before = checksum(image)
        for args in ((), ("--commit",)):
            expect_error(binary, image, "--to", "btrfs", *args,
                         message=f"ext4 {feature} requires a staged file copy".encode())
        assert checksum(image) == before
        run(binary, image, "--to", "btrfs", "--allow-lossy-metadata")
        convert(binary, image, "btrfs", "--allow-lossy-metadata")
        with mount(root / f"copy-layout-dest-{feature}", image, "btrfs") as dest:
            assert (dest / "nested/file").read_bytes() == b"small inline or clustered payload"
            assert (dest / "alias").stat().st_ino == (dest / "nested/file").stat().st_ino
    print("Verified conversion of inline-data and bigalloc ext4 layouts", flush=True)


def ext4_small_image_and_native_times(root, binary):
    stamp = (1_700_000_000_123_456_789, 1_700_000_000_987_654_321)
    for size in (32, 64):
        value = b"x" * (12000 if size == 64 else 1000)
        image = root / f"small-native-{size}.img"
        sparse_image(image, size)
        run("mkfs.ext4", "-q", "-b", "4096", "-O", "ea_inode", image)
        with mount(root / f"small-native-source-{size}", image, "ext4", writable=True) as src:
            (src / "file").write_bytes(b"small image payload")
            (src / "link").symlink_to("file")
            os.setxattr(src / "file", "user.large", value)
            for name in ("file", "link"):
                os.utime(src / name, ns=stamp, follow_symlinks=False)
            run("chattr", "+i", src / "file")
        before = checksum(image)
        for flags in ((), ("--commit",)):
            expect_error(binary, image, "--to", "btrfs", *flags, message=b"targets below 112 MiB")
        assert checksum(image) == before
        if size == 32:
            wide = root / "small-native-wide.img"
            run("cp", "--sparse=always", image, wide)
            with mount(root / "small-native-wide-source", wide, "ext4", writable=True) as src:
                run("chattr", "-i", src / "file")
                os.setxattr(src / "file", "user.large", b"x" * 12000)
            wide_before = checksum(wide)
            for flags in ((), ("--commit",)):
                expect_error(binary, wide, "--to", "btrfs", "--allow-lossy-metadata", *flags,
                             message=b"Supply --size-mib 45 or larger")
            assert checksum(wide) == wide_before

        native = root / f"expanded-native-{size}.img"
        run("cp", "--sparse=always", image, native)
        convert(binary, native, "btrfs", "--size-mib", "128")
        convert(binary, image, "btrfs", "--allow-lossy-metadata")
        assert image.stat().st_size == size * 1024**2
        assert native.stat().st_size == 128 * 1024**2
        for output, kind in ((image, "copy"), (native, "native")):
            with mount(root / f"small-native-dest-{size}-{kind}", output, "btrfs") as dest:
                for name in ("file", "link"):
                    st = (dest / name).lstat()
                    assert (st.st_atime_ns, st.st_mtime_ns) == stamp, (kind, name, st)
                assert (dest / "link").readlink() == Path("file")
                assert (dest / "file").read_bytes() == b"small image payload"
                assert os.getxattr(dest / "file", "user.large") == value
                assert b"i" in run("lsattr", "-d", dest / "file").split()[0]
    print("Verified small ext4 image conversion and native symlink timestamps", flush=True)


def ext4_protected_root(root, binary):
    for flag in ("i", "a"):
        image = root / f"protected-root-{flag}.img"
        sparse_image(image, 256)
        run("mkfs.ext4", "-q", "-b", "4096", image)
        with mount(root / f"protected-root-ext4-{flag}", image, "ext4", writable=True) as src:
            (src / "payload").write_bytes(b"root protection")
            run("chattr", f"+{flag}", src)
        convert(binary, image, "btrfs")
        with mount(root / f"protected-root-btrfs-{flag}", image, "btrfs") as dest:
            assert flag.encode() in run("lsattr", "-d", dest).split()[0]
            assert (dest / "payload").read_bytes() == b"root protection"
            assert not (dest / "ext2_saved").exists()
    print("Verified native conversion of immutable and append-only ext4 roots", flush=True)


def btrfs_export_timestamp_boundaries(root, binary):
    cases = {
        "minimum": (-2_147_483_648 * 10**9 + 123_456_700, -1),
        "maximum": (0x37fff_ffff * 10**9 + 456_789_100, 0x37fff_ffff * 10**9 + 999_999_900),
    }
    image = root / "time-boundaries.img"
    sparse_image(image, 256)
    run("mkfs.btrfs", "-q", "-K", image)
    with mount(root / "time-boundaries-source", image, "btrfs", writable=True) as source:
        for name, times in cases.items():
            path = source / name
            path.write_bytes(name.encode())
            os.utime(path, ns=times)
            st = path.stat()
            assert (st.st_atime_ns, st.st_mtime_ns) == times

    ntfs = root / "time-boundaries.ntfs"
    run("cp", "--sparse=always", image, ntfs)
    convert(binary, ntfs, "ntfs")
    convert(binary, image, "ext4")
    mounted = root / "time-boundaries-ntfs"
    mounted.mkdir()
    run("ntfs-3g", "-o", "ro,norecover", ntfs, mounted)
    try:
        for name, times in cases.items():
            _, modified, accessed, _ = struct.unpack(
                "=QQQQ", os.getxattr(mounted / name, "system.ntfs_times")
            )
            expected = tuple(116_444_736_000_000_000 + value // 100 for value in times)
            assert (accessed, modified) == expected, (name, accessed, modified, expected)
    finally:
        run("fusermount3", "-u", mounted)
    with mount(root / "time-boundaries-ext4", image, "ext4") as dest:
        for name, times in cases.items():
            st = (dest / name).stat()
            assert (st.st_atime_ns, st.st_mtime_ns) == times

    imported = root / "time-boundaries-import.img"
    convert(binary, ntfs, "btrfs", "--allow-lossy-metadata")
    with mount(imported, ntfs, "btrfs") as dest:
        for name, times in cases.items():
            st = (dest / name).stat()
            assert (st.st_atime_ns, st.st_mtime_ns) == tuple(value // 100 * 100 for value in times)

    invalid_image = root / "time-out-of-range.img"
    sparse_image(invalid_image, 256)
    run("mkfs.btrfs", "-q", "-K", invalid_image)
    wide_times = {
        "early": (-2_208_988_800 * 10**9 + 123_456_789, 0),
        "future": (0, 16_725_225_600 * 10**9 + 987_654_321),
    }
    with mount(root / "time-out-of-range-source", invalid_image, "btrfs", writable=True) as source:
        for name, times in wide_times.items():
            (source / name).write_bytes(name.encode())
            os.utime(source / name, ns=times)
            observed = (source / name).stat()
            assert (observed.st_atime_ns, observed.st_mtime_ns) == times
        os.link(source / "early", source / "early-alias")
    before = checksum(invalid_image)
    for flags in ((), ("--commit",)):
        expect_error(binary, invalid_image, "--to", "ext4", *flags, message=b"timestamp outside the ext4 range")
    assert checksum(invalid_image) == before
    run(binary, invalid_image, "--to", "ntfs")
    convert(binary, invalid_image, "ntfs")
    mounted = root / "wide-times-ntfs"
    mounted.mkdir()
    run("ntfs-3g", "-o", "ro,norecover", invalid_image, mounted)
    try:
        assert (mounted / "early").stat().st_ino == (mounted / "early-alias").stat().st_ino
        for name, times in wide_times.items():
            _, modified, accessed, _ = struct.unpack(
                "=QQQQ", os.getxattr(mounted / name, "system.ntfs_times")
            )
            expected = tuple(116_444_736_000_000_000 + value // 100 for value in times)
            assert (accessed, modified) == expected
    finally:
        run("fusermount3", "-u", mounted)

    print("Verified Btrfs timestamp boundaries through ext4 and an NTFS round trip", flush=True)


def preserve_preallocation(root, binary, source_kind, destination_kind):
    root.mkdir()
    mib = 1024**2
    image = root / "preallocation.img"
    sparse_image(image, 256)
    if source_kind == "ext4":
        run("mkfs.ext4", "-q", "-b", "4096", image)
    else:
        run("mkfs.btrfs", "-q", "-K", image)
    with mount(root / "preallocation-source", image, source_kind, writable=True) as src:
        mixed = src / "mixed"
        mixed.write_bytes(b"head")
        run("fallocate", "-o", "8M", "-l", "4M", mixed)
        run("fallocate", "-n", "-o", "16M", "-l", "2M", mixed)
        os.link(mixed, src / "alias")
        empty = src / "empty"
        empty.touch()
        run("fallocate", "-n", "-o", "4M", "-l", "1M", empty)
        timestamp = 1_700_000_000_123_456_789
        os.utime(mixed, ns=(timestamp, timestamp))

    for_ntfs = root / "preallocation-to-ntfs.img"
    run("cp", "--sparse=always", image, for_ntfs)
    before = checksum(for_ntfs)
    if source_kind == "ext4":
        forward = binary.with_name("ext4-to-ntfs")
        expect_error(forward, for_ntfs, "--commit", message=b"2 files have preallocated ranges")
        assert checksum(for_ntfs) == before
        run(forward, for_ntfs, "--commit", "--verify-data", "--allow-lossy-metadata")
        with mount(root / "preallocation-protect", image, source_kind, writable=True) as src:
            run("chattr", "+iAd", src / "mixed")
            run("chattr", "+a", src / "empty")
    else:
        expect_error(binary, for_ntfs, "--to", "ntfs", "--commit", message=b"has preallocated ranges")
        assert checksum(for_ntfs) == before
        convert(binary, for_ntfs, "ntfs", "--allow-lossy-metadata")
    assert run("ntfscat", for_ntfs, "/mixed") == b"head" + bytes(12 * mib - 4)

    convert(binary, image, destination_kind)
    with mount(root / "preallocation-destination", image, destination_kind) as dest:
        mixed = dest / "mixed"
        actual = mixed.stat()
        assert actual.st_size == 12 * mib
        assert (actual.st_atime_ns, actual.st_mtime_ns) == (timestamp, timestamp), actual
        assert actual.st_ino == (dest / "alias").stat().st_ino
        assert actual.st_blocks * 512 == 4096 + 6 * mib
        assert mixed.read_bytes() == b"head" + bytes(12 * mib - 4)
        empty = dest / "empty"
        assert empty.stat().st_size == 0
        assert empty.stat().st_blocks * 512 == mib

        def logical_ranges(path):
            for row in run("filefrag", "-b1", "-v", "-e", path).splitlines():
                columns = row.split(b":")
                if columns[0].strip().isdigit():
                    start, end = columns[1].split(b"..")
                    yield int(start), int(end) + 1

        assert list(logical_ranges(mixed)) == [
            (0, 4096), (8 * mib, 12 * mib), (16 * mib, 18 * mib)
        ]
        assert list(logical_ranges(empty)) == [(4 * mib, 5 * mib)]
        if source_kind == "ext4":
            assert set(b"iAd") <= set(run("lsattr", "-d", mixed).split()[0])
            assert b"a" in run("lsattr", "-d", empty).split()[0]
    print(f"Verified {source_kind} to {destination_kind} preallocation and {source_kind} to NTFS loss consent", flush=True)


def btrfs_ntfs_metadata_preflight(root, binary):
    image = root / "ntfs-export-preflight.img"
    sparse_image(image, 256)
    run("mkfs.btrfs", "-q", "-K", image)
    with mount(root / "ntfs-export-preflight-source", image, "btrfs", writable=True) as src:
        for name in ("mode", "owner", "xattr", "acl", "flags"):
            (src / name).write_bytes(name.encode())
        (src / "mode").chmod(0o750)
        os.chown(src / "owner", 12345, 12345)
        os.setxattr(src / "xattr", "user.fixture", b"value")
        os.link(src / "xattr", src / "alias")
        run("setfacl", "-m", "u:12345:r--", src / "acl")
        run("chattr", "+S", src / "flags")
        (src / "lost+found").mkdir(mode=0o700)
    before = checksum(image)
    for args in ((), ("--commit",)):
        expect_error(binary, image, "--to", "ntfs", *args,
                     message=b"5 inodes have extended attributes or non-default POSIX")
    assert checksum(image) == before
    run(binary, image, "--to", "ntfs", "--allow-lossy-metadata")
    convert(binary, image, "ntfs", "--allow-lossy-metadata")
    assert run("ntfscat", image, "/alias") == b"xattr"

    image = root / "ntfs-export-link-limit.img"
    sparse_image(image, 256)
    run("mkfs.btrfs", "-q", "-K", image)
    with mount(root / "ntfs-export-link-limit-source", image, "btrfs", writable=True) as src:
        (src / "original").write_bytes(b"links")
        for index in range(1024):
            os.link(src / "original", src / f"link-{index}")
        assert (src / "original").stat().st_nlink == 1025
    before = checksum(image)
    for args in ((), ("--commit",)):
        expect_error(binary, image, "--to", "ntfs", *args,
                     message=b"exceeds the NTFS hard-link limit of 1024")
    assert checksum(image) == before
    print("Verified Btrfs preflight for POSIX metadata loss and NTFS hard-link limits", flush=True)


def ntfs_filename_boundaries(root, binary):
    payload = b"filename boundary"
    data_file = root / "filename-payload"
    data_file.write_bytes(payload)
    names = ("é" * 127 + "a", "😀" * 63 + "abc", "line\nbreak", "trailing. ", ".dot")
    for oversized in (False, True):
        base = root / f"ntfs-names-{oversized}.img"
        make_ntfs(base, root / f"ntfs-names-src-{oversized}", {"ordinary": payload})
        for name in names:
            run("ntfscp", base, data_file, "/" + name)
        if oversized:
            run("ntfscp", base, data_file, "/😀" + "é" * 126)
        before = checksum(base)
        for kind in ("ext4", "btrfs"):
            target = root / f"ntfs-names-{oversized}-{kind}.img"
            if kind == "ext4":
                cmd = (binary.with_name("ntfs-to-ext4"), "--verify-data", base, target)
            else:
                run("cp", "--sparse=always", base, target)
                cmd = (binary, target, "--to", "btrfs", "--allow-lossy-metadata")
            if oversized:
                if kind == "btrfs":
                    expect_error(*cmd, message=b"filename exceeds the Btrfs limit of 255 bytes")
                    cmd += ("--commit",)
                filesystem = "Btrfs" if kind == "btrfs" else "ext4"
                expect_error(*cmd, message=f"filename exceeds the {filesystem} limit of 255 bytes".encode())
                if kind == "btrfs":
                    assert checksum(target) == before
                else:
                    assert not target.exists()
            else:
                run(*cmd, *(("--commit",) if kind == "btrfs" else ()))
                with mount(root / f"ntfs-names-dst-{kind}", target, kind) as dest:
                    for name in names:
                        assert (dest / name).read_bytes() == payload
        assert checksum(base) == before

    image = root / "non-utf8-btrfs.img"
    sparse_image(image, 256)
    run("mkfs.btrfs", "-q", "-K", image)
    name = os.fsdecode(b"non-utf8-\xff")
    with mount(root / "non-utf8-src", image, "btrfs", writable=True) as src:
        (src / name).write_bytes(payload)
    before = checksum(image)
    for flags in ((), ("--commit",)):
        expect_error(binary, image, "--to", "ntfs", *flags,
                     message=b"NTFS export filename is not valid UTF-8")
    assert checksum(image) == before
    convert(binary, image, "ext4")
    with mount(root / "non-utf8-dst", image, "ext4") as dest:
        assert (dest / name).read_bytes() == payload
    print("Verified filename byte limits and non-UTF-8 name handling", flush=True)


def verify_staged_link_identity(root, binary):
    source = root / "link-identity.img"
    sparse_image(source, 256)
    run("mkfs.btrfs", "-q", "-K", source)
    with mount(root / "link-identity-source", source, "btrfs", writable=True) as src:
        for name in ("one", "two"):
            (src / name).write_bytes(b"identical payload")
            os.utime(src / name, ns=(1_700_000_000_000_000_000,) * 2)
        assert (src / "one").stat().st_ino != (src / "two").stat().st_ino

    hooks = root / "link-identity-hooks"
    hooks.mkdir()
    wrapper = hooks / "rsync"
    wrapper.write_text("""#!/usr/bin/env python3
import os
from pathlib import Path
import subprocess
import sys

args = sys.argv[1:]
subprocess.run([os.environ["TEST_REAL_RSYNC"], *args], check=True)
if "--dry-run" not in args:
    stage = Path(args[-1])
    stamp = stage.stat()
    (stage / "two").unlink()
    os.link(stage / "one", stage / "two")
    os.utime(stage, ns=(stamp.st_atime_ns, stamp.st_mtime_ns))
""")
    wrapper.chmod(0o700)
    environment = dict(os.environ, PATH=f"{hooks}:{os.environ['PATH']}",
                       TEST_REAL_RSYNC=shutil.which("rsync"))
    for kind in ("ext4", "ntfs"):
        image = root / f"link-identity-{kind}.img"
        run("cp", "--sparse=always", source, image)
        before = checksum(image)
        outcome = subprocess.run([binary, image, "--to", kind, "--commit"],
                                 env=environment, capture_output=True, timeout=60)
        assert outcome.returncode != 0, outcome.stdout.decode()
        assert b"unrelated source entries share a staged inode" in outcome.stderr, outcome.stderr.decode()
        assert checksum(image) == before
    print("Verified Btrfs export refuses accidental hard links even when file checksums match", flush=True)


def publication_failures(root, binary):
    tool = root / "sync_fault.so"
    run("cc", "-shared", "-fPIC", Path(__file__).with_name("sync_fault.c"), "-o", tool, "-ldl")
    tree = root / "sync-tree"
    tree.mkdir()
    payload = b"failure injection fixture"
    (tree / "payload").write_bytes(payload)
    ext4 = root / "sync-source-ext4.img"
    make_ext4(ext4, tree, 256)
    btrfs = root / "sync-source-btrfs.img"
    sparse_image(btrfs, 256)
    run("mkfs.btrfs", "-q", "-K", "-r", tree, btrfs)
    ntfs = root / "sync-source-ntfs.img"
    make_ntfs(ntfs, root / "sync-source-ntfs", {"payload": payload})

    routes = ((ext4, "btrfs"), (ntfs, "btrfs"), (btrfs, "ext4"), (btrfs, "ntfs"))
    for source, kind in routes:
        for phase in ("before-rename", "after-rename"):
            case = root / f"{source.stem}-to-{kind}-{phase}"
            case.mkdir()
            image = case / "sync.img"
            run("cp", "--sparse=always", source, image)
            before = checksum(image)
            env = dict(os.environ, LD_PRELOAD=str(tool), CONVERTER_SYNC_PARENT=str(case),
                       CONVERTER_SYNC_FAIL=phase)
            command = [binary, image, "--to", kind, "--commit"]
            if source == ntfs:
                command.append("--allow-lossy-metadata")
            result = subprocess.run(command, env=env, capture_output=True, timeout=60)
            assert result.returncode != 0, result.stdout
            if phase == "before-rename":
                assert b"could not sync destination directory before publication" in result.stderr, result.stderr
                assert checksum(image) == before
            else:
                assert b"image published at" in result.stderr, result.stderr
                assert run("blkid", "-p", "-s", "TYPE", "-o", "value", image).strip() == kind.encode()
                if kind == "ntfs":
                    assert run("ntfscat", image, "/payload") == payload
                else:
                    with mount(case / "published", image, kind) as dest:
                        assert (dest / "payload").read_bytes() == payload

    tree = root / "dirty-ext4-tree"
    tree.mkdir()
    dirty = root / "dirty-ext4.img"
    make_ext4(dirty, tree, 256)
    run("debugfs", "-w", "-R", "set_super_value state 0", dirty)
    before = checksum(dirty)
    expect_error(binary, dirty, "--to", "btrfs", "--commit", message=b"ext4 must be cleanly unmounted")
    assert checksum(dirty) == before

    image = root / "capacity.img"
    make_ntfs(image, root / "capacity-prepare", {"payload": os.urandom(40 * 1024**2)})
    before = checksum(image)
    expect_error(binary, image, "--to", "btrfs", "--size-mib", "32", "--commit",
                 "--allow-lossy-metadata", message=b"rsync failed")
    assert checksum(image) == before
    print("Verified publication sync failures on all four Btrfs routes and out-of-space rollback", flush=True)


def races(root, binary, workers, interrupted):
    root.mkdir()
    tree = root / "tree"
    tree.mkdir()
    (tree / "payload").write_bytes(b"race")
    image = root / "race.img"
    make_ext4(image, tree, 256)
    before = checksum(image)
    mounts = root / "mounts"
    mounts.mkdir()
    gate, env = gate_tool(root, "btrfs-convert", pause_after=True)
    env["TMPDIR"] = str(mounts)
    command = (binary, image, "--to", "btrfs", "--commit")
    leader = spawn(*command, env=env)
    challengers = []
    try:
        wait_ready(gate, 1, [leader])
        challengers = [spawn(*command, env=env) for _ in range(workers - 1)]
        for child in challengers:
            _, stderr = child.communicate(timeout=20)
            assert child.returncode != 0 and b"could not lock source" in stderr, stderr
        assert checksum(image) == before
        if interrupted:
            stop([leader])
            assert checksum(image) == before
            run("e2fsck", "-fn", image)
        else:
            (gate / "release").touch()
            _, stderr = leader.communicate(timeout=30)
            assert leader.returncode == 0, stderr
            assert run("blkid", "-p", "-s", "TYPE", "-o", "value", image).strip() == b"btrfs"
    finally:
        stop([leader, *challengers])
        for directory in mounts.iterdir():
            if os.path.ismount(directory):
                run("umount", directory)


def shared_ntfs_export(root, binary):
    tree = root / "shared-ntfs-tree"
    tree.mkdir()
    files = {
        "Case": b"uppercase takes the original name",
        "case": b"lowercase gets a suffix",
        "question?": b"reserved punctuation is translated",
        "executable": b"POSIX modes require consent",
    }
    for name, data in files.items():
        (tree / name).write_bytes(data)
    (tree / "executable").chmod(0o755)

    ext4 = root / "shared-ntfs-ext4.img"
    make_ext4(ext4, tree, 256)
    btrfs = root / "shared-ntfs-btrfs.img"
    sparse_image(btrfs, 256)
    run("mkfs.btrfs", "-q", "-K", "-r", tree, btrfs)

    # The Btrfs CLI must run with no ext4-to-NTFS executable beside it.
    standalone_dir = root / "btrfs-only-binary"
    standalone_dir.mkdir()
    standalone = standalone_dir / binary.name
    shutil.copy2(binary, standalone)
    commands = (
        (binary.with_name("ext4-to-ntfs"), ext4, "--commit", "--verify-data"),
        (standalone, btrfs, "--to", "ntfs", "--commit"),
    )
    for image, command in zip((ext4, btrfs), commands):
        before = checksum(image)
        expect_error(*command, message=b"non-default POSIX")
        assert checksum(image) == before
        expect_error(*command, "--allow-lossy-metadata", "--label", "😀" * 17,
                     message=b"invalid ntfs volume label")
        assert checksum(image) == before
        report = run(*command, "--allow-lossy-metadata")
        assert b'"case" -> "case_1"' in report
        assert b'"question?" -> "question_"' in report
        for original, output in (
            ("Case", "Case"),
            ("case", "case_1"),
            ("question?", "question_"),
            ("executable", "executable"),
        ):
            assert run("ntfscat", image, "/" + output) == files[original]
    print("Verified shared NTFS rename and loss policy without a sibling executable", flush=True)


def byte_named_image_paths(root, binary):
    images = root / os.fsdecode(b"images-\xff")
    images.mkdir()
    scratch = images / os.fsdecode(b"scratch-\xfe")
    scratch.mkdir()
    tree = root / "byte-path-tree"
    tree.mkdir()
    payload = b"host image paths use raw bytes"
    (tree / "payload").write_bytes(payload)
    forward = binary.with_name("ext4-to-ntfs")
    reverse = binary.with_name("ntfs-to-ext4")

    ntfs = images / os.fsdecode(b"-to-ntfs-\xfd.img")
    make_ext4(ntfs, tree, 128)
    before = checksum(ntfs)
    expect_error(forward, ntfs, "--label", b"bad-\xff", message=b"requires a UTF-8 value")
    assert checksum(ntfs) == before
    run(forward, "--commit", "--verify-data", "--temp-dir", scratch, "--", ntfs.name, cwd=images)
    assert run("ntfscat", ntfs, "/payload") == payload

    restored = images / os.fsdecode(b"restored-\xfc.img")
    run(reverse, "--verify-data", ntfs, restored)
    assert run("debugfs", "-R", "cat /payload", restored) == payload

    linux = images / os.fsdecode(b"linux-\xfb.img")
    make_ext4(linux, tree, 256)
    convert(binary, linux, "btrfs")
    with mount(root / "byte-path-linux", linux, "btrfs") as dest:
        assert (dest / "payload").read_bytes() == payload

    convert(binary, linux, "ext4")
    assert run("debugfs", "-R", "cat /payload", linux) == payload

    convert(binary, ntfs, "btrfs", "--allow-lossy-metadata", "--size-mib", "256")
    with mount(root / "byte-path-ntfs", ntfs, "btrfs") as dest:
        assert (dest / "payload").read_bytes() == payload

    convert(binary, ntfs, "ntfs", "--allow-lossy-metadata")
    assert run("ntfscat", ntfs, "/payload") == payload
    print("Verified non-UTF-8 host image paths across all six conversions", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binaries", type=Path, required=True)
    parser.add_argument("--files", type=int, default=3000)
    parser.add_argument("--workers", type=int, default=16)
    args = parser.parse_args()
    binary = args.binaries.resolve() / "btrfs-converter"
    with tempfile.TemporaryDirectory(prefix="btrfs-converter-test-") as name:
        root = Path(name)
        shared_ntfs_export(root, binary)
        byte_named_image_paths(root, binary)
        ext4_round_trip(root, binary, args.files)
        ntfs_cases(root, binary)
        ntfs_dos_attributes(root, binary)
        ntfs_to_btrfs_timestamps(root, binary)
        preserve_protection_and_empty_directory(root, binary)
        metadata_behavior(root, binary)
        project_and_directory_sync(root, binary)
        verity_loss_guard(root, binary)
        btrfs_quota_and_compression(root, binary)
        btrfs_large_xattrs(root, binary)
        ext4_xattr_geometry(root, binary)
        ext4_small_blocks(root, binary)
        ext4_protected_root(root, binary)
        ext4_small_image_and_native_times(root, binary)
        ext4_copy_only_layouts(root, binary)
        preserve_preallocation(root / "btrfs-reservations", binary, "btrfs", "ext4")
        preserve_preallocation(root / "ext4-reservations", binary, "ext4", "btrfs")
        btrfs_export_timestamp_boundaries(root, binary)
        btrfs_ntfs_metadata_preflight(root, binary)
        ntfs_filename_boundaries(root, binary)
        verify_staged_link_identity(root, binary)
        publication_failures(root, binary)
        races(root / "race", binary, args.workers, False)
        races(root / "interrupted", binary, args.workers, True)
        print(f"Verified {args.workers}-process contention and interruption before Btrfs publication", flush=True)


if __name__ == "__main__":
    main()
