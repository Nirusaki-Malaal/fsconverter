#!/usr/bin/env python3
"""Round-trip NTFS ADS through Linux companion inodes on disposable partitions."""
import argparse
import hashlib
import os
import re
import subprocess
import tempfile
from contextlib import contextmanager
from pathlib import Path
from partition_fixture import run, sparse_image
from partition_no_copy import blocks_for

TAG = "trusted.fsconverter.streams"

@contextmanager
def fixture(root):
    disk = root / "disk.img"
    sparse_image(disk, 656)
    # Write the table before attaching, avoiding sfdisk's global sync on a
    # running host that can have unrelated blocked storage devices.
    run("sfdisk", "--no-tell-kernel", disk, input=b"label: gpt\nstart=2048, size=1310720, type=linux\n")
    loop = run("losetup", "--find", "--show", "--partscan", disk).decode().strip()
    device = Path(loop + "p1")
    try:
        run("udevadm", "wait", "--timeout=15", device)
        yield disk, device
    finally:
        run("losetup", "--detach", loop)


def seed(root):
    source = root / "source.ntfs"
    sparse_image(source, 256)
    mount = root / "mount"
    mount.mkdir()
    run("mkntfs", "-FQq", source)
    data = {
        ("file", "Zone.Identifier"): b"[ZoneTransfer]\r\nZoneId=3\r\n",
        ("file", "large λ 漢"): bytes(range(256)) * 8192,
        ("file", "$DATA"): b"a stream literally named $DATA",
        ("file", "empty"): b"",
        ("dir", "directory note"): b"directory stream",
        ("dir", "large directory stream"): b"directory payload" * 8192,
        ("file", "quote ' name"): b"quoted",
        ("file", "x" * 255): b"long name",
    }
    # Force extension records and a nonresident attribute list in source/output.
    data.update({("file", f"extra-{i:03d}"): f"stream {i}".encode() for i in range(70)})
    run("ntfs-3g", "-o", "streams_interface=windows", source, mount)
    try:
        (mount / "file").write_bytes(b"main file" * 2048)
        os.link(mount / "file", mount / "alias")
        (mount / "dir").mkdir()
        # Existing names must never be overwritten by a generated store.
        (mount / ".fsconverter-streams-0").mkdir()
        (mount / ".fsconverter-streams-0" / "user-file").write_bytes(b"user namespace" * 1024)
        for (host, name), value in data.items():
            (mount / f"{host}:{name}").write_bytes(value)
        with (mount / "file:sparse").open("wb") as file:
            file.write(b"head")
            file.seek(256 * 1024)
            file.write(b"tail")
        data["file", "sparse"] = b"head" + bytes(256 * 1024 - 4) + b"tail"
    finally:
        run("fusermount3", "-u", mount)
    run("ntfs-3g", "-o", "streams_interface=xattr", source, mount)
    try:
        os.setxattr(mount, "user.root note", b"root stream")
        data["", "root note"] = b"root stream"
    finally:
        run("fusermount3", "-u", mount)
    return source, mount, data


def ntfs_stream_blocks(device, host):
    """Read each DATA attribute separately, including split attribute records."""
    streams = {}
    report = run("ntfsinfo", "-v", "-F", "/" + host, device).decode()
    for attr in report.split("\nDumping attribute ")[1:]:
        if not attr.startswith("$DATA (0x80)"):
            continue
        field = re.search(r"^\s*Attribute name:\s*'(.*)'$", attr, re.MULTILINE)
        name = field[1] if field else ""
        blocks = streams.setdefault(name, [])
        if "Runlist:" not in attr:
            continue
        for row in attr.split("Runlist:", 1)[1].splitlines()[1:]:
            fields = row.split()
            if len(fields) != 3 or not fields[0].startswith("0x"):
                break
            if fields[1] != "<HOLE>":
                start, length = int(fields[1], 16), int(fields[2], 16)
                blocks.extend(range(start, start + length))
    return streams


def source_digest(disk):
    digest = hashlib.sha256()
    with disk.open("rb") as file:
        file.seek(1024**2)
        for _ in range(256): digest.update(file.read(1024**2))
    return digest.digest()


def convert(binary, device, origin, target, mixed=True, backend_flags=()):
    command = [binary, "convert", device, origin, target, "--commit", "--allow-lossy-metadata"]
    if mixed: command.append("--allow-data-rewrite")
    return subprocess.run([*command,*backend_flags], capture_output=True, timeout=180)


def carriers(mount, expected):
    owners = {}
    found = {}
    store = None
    for path in [mount, *mount.rglob("*")]:
        try: tag = os.getxattr(path, TAG)
        except OSError: continue
        assert tag[:8] == b"FSCADS01"
        if tag[8] == 0: store = path
        elif tag[8] == 1: owners[int.from_bytes(tag[9:17], "little")] = path
        else:
            found[int.from_bytes(tag[9:17], "little"), tag[17:-4].decode("utf-16le")] = path
    assert store and store.name != ".fsconverter-streams-0"
    result = {}
    for (owner, name), path in found.items():
        host = owners[owner].relative_to(mount).as_posix()
        if host == ".": host = ""
        if host == "alias": host = "file"
        assert path.read_bytes() == expected[host, name], (host, name)
        result[host, name] = path
    assert set(result) == set(expected)
    return store, result


def exercise(root, binary, routes=("ext4", "btrfs"), backend_flags=()):
    source, mount, expected = seed(root)
    for intermediate in routes:
        case = root / intermediate
        case.mkdir()
        with fixture(case) as (disk, device):
            run("dd", f"if={source}", f"of={device}", "bs=1M", "conv=fsync", "status=none")
            table = run("sfdisk", "--dump", disk)
            main_blocks = ntfs_stream_blocks(device, "file")[""]
            original_streams = {(host, name): blocks for host in ("file", "dir", "")
                                for name, blocks in ntfs_stream_blocks(device, host).items()
                                if name and blocks}
            before = source_digest(disk)
            result = convert(binary, device, "ntfs", intermediate, mixed=False, backend_flags=backend_flags)
            assert result.returncode, result.stderr
            run(binary, "recover", device)
            assert source_digest(disk) == before
            result = convert(binary, device, "ntfs", intermediate, backend_flags=backend_flags)
            assert result.returncode == 0, (result.stdout.decode(errors="replace")[-4000:], result.stderr.decode(errors="replace"))
            assert b"alternate streams" in result.stdout
            run("mount", "-t", intermediate, device, mount)
            try:
                store, mapping = carriers(mount, expected)
                assert blocks_for(device, intermediate, "file", mount) == main_blocks
                carrier_blocks = {key: blocks_for(device, intermediate, str(path.relative_to(mount)), mount)
                                  for key, path in mapping.items()}
                for key, blocks in original_streams.items():
                    assert carrier_blocks[key] == blocks, ("stream relocated", intermediate, key)
                assert (mount / "alias").stat().st_ino == (mount / "file").stat().st_ino
                assert (mount / ".fsconverter-streams-0/user-file").read_bytes() == b"user namespace" * 1024
                # Tags survive user renames. Change every hardlink name, one
                # owner directory, the store, and one carrier filename.
                (mount / "file").rename(mount / "renamed")
                (mount / "alias").rename(mount / "renamed-alias")
                (mount / "dir").rename(mount / "renamed-dir")
                next(iter(mapping.values())).rename(store / "renamed-carrier")
                store.rename(mount / "renamed-store")
            finally:
                run("umount", mount)
            run("e2fsck", "-fn", device) if intermediate == "ext4" else run("btrfs", "check", "--readonly", "--check-data-csum", device)
            result = convert(binary, device, intermediate, "ntfs", backend_flags=backend_flags)
            assert result.returncode == 0, (result.stdout.decode(errors="replace")[-4000:], result.stderr.decode(errors="replace"))
            run("ntfsfix", "-n", device)
            assert run("sfdisk", "--dump", disk) == table
            for (host, name), value in expected.items():
                host = {"file":"renamed", "dir":"renamed-dir", "":""}[host]
                assert run("ntfscat", "-n", name, device, "/" + host) == value, (host, name)
            assert ntfs_stream_blocks(device, "renamed")[""] == main_blocks
            assert ntfs_stream_blocks(device, "renamed-alias")[""] == main_blocks
            for host in ("file", "dir", ""):
                output_host = {"file":"renamed", "dir":"renamed-dir", "":""}[host]
                restored = ntfs_stream_blocks(device, output_host)
                for (owner, name), blocks in carrier_blocks.items():
                    if owner == host:
                        assert restored[name] == blocks, ("restored stream relocated", host, name)
            print(f"NTFS -> {intermediate} -> NTFS: {len(expected)} streams, directory/root streams, hardlinks, names, renames, bytes, GPT and checkers passed", flush=True)

if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="fsconverter-streams-") as directory:
        exercise(Path(directory), args.binary.resolve())
