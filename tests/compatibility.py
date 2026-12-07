#!/usr/bin/env python3
"""Exercise filesystem-specific metadata and publication failure handling."""

import argparse
import datetime
import os
import re
import shutil
from pathlib import Path
import struct
import subprocess
import tempfile

from stress import checksum, expect_error, make_ext4, make_ntfs, run, sparse_image


def expect_write_failure(command, env, message):
    result = subprocess.run(command, capture_output=True, env=env, timeout=60)
    assert result.returncode != 0 and message in result.stderr, result.stderr.decode()


def sync_failures(root, forward, reverse, ext4, ntfs):
    preload = root / "sync_fault.so"
    run("cc", "-shared", "-fPIC", "-Wall", "-Wextra", Path(__file__).with_name("sync_fault.c"), "-o", preload, "-ldl")
    for is_forward in (True, False):
        for phase in ("before-rename", "after-rename"):
            case = root / f"{is_forward}-{phase}"
            case.mkdir()
            source = case / "source.img"
            run("cp", "--sparse=always", ext4 if is_forward else ntfs, source)
            before = checksum(source)
            target = source if is_forward else case / "output.img"
            command = (forward, source, "--commit") if is_forward else (reverse, source, target)
            env = dict(os.environ, LD_PRELOAD=str(preload), CONVERTER_SYNC_PARENT=str(case), CONVERTER_SYNC_FAIL=phase)
            if phase == "before-rename":
                expect_write_failure(command, env, b"could not sync destination directory before publication")
                assert checksum(source) == before
                assert is_forward or not target.exists()
            else:
                expect_write_failure(command, env, b"image published at")
                if is_forward:
                    assert run("ntfscat", target, "/payload") == b"data"
                else:
                    assert checksum(source) == before
                    run("e2fsck", "-fn", target)
                    assert run("debugfs", "-R", "cat /payload", target) == b"data"
    print("EIO before and after rename handled in both directions", flush=True)


def timestamp_and_path(root, forward):
    directory = root / "timestamp"
    directory.mkdir()
    tree = directory / "tree"
    tree.mkdir()
    (tree / "payload").write_bytes(b"data")
    os.utime(tree / "payload", ns=(-10**9, 2_300_000_000 * 10**9))
    (tree / "Case").write_bytes(b"upper")
    (tree / "case").write_bytes(b"lower")
    (tree / "case_1").write_bytes(b"occupied suffix")
    (tree / "É.txt").write_bytes(b"upper accent")
    (tree / "é.txt").write_bytes(b"lower accent")
    nested = tree
    for name in ("a" * 210, "b" * 120, "c" * 120):
        nested /= name
        nested.mkdir()
    (nested / "file").write_bytes(b"deep data")

    source = directory / "source.img"
    make_ext4(source, tree, 64)
    future = 2_300_000_000
    fraction = 123_456_700
    # The low signed field wraps; the extra bits encode the epoch and nanoseconds.
    run("debugfs", "-w", "-R", f"set_inode_field /payload mtime @{future}", source)
    run("debugfs", "-w", "-R", f"set_inode_field /payload mtime_extra {(fraction << 2) | 1}", source)
    run("debugfs", "-w", "-R", "set_inode_field /payload atime_extra 0", source)
    result = subprocess.run([forward, source, "--commit", "--verify-data"], capture_output=True, timeout=30)
    assert result.returncode == 0, result.stderr.decode()
    assert b"paths need long-path support" in result.stderr
    mount = directory / "mount"
    mount.mkdir()
    run("ntfs-3g", "-o", "ro,norecover", source, mount)
    try:
        stat = (mount / "payload").stat()
        assert stat.st_mtime_ns == future * 10**9 + fraction, (
            datetime.datetime.fromtimestamp(stat.st_mtime, datetime.timezone.utc), stat.st_mtime_ns
        )
        assert stat.st_atime_ns == -10**9, stat.st_atime_ns
        assert (mount / "Case").read_bytes() == b"upper"
        assert (mount / "case_1").read_bytes() == b"occupied suffix"
        assert (mount / "case_2").read_bytes() == b"lower"
        assert (mount / "É.txt").read_bytes() == b"upper accent"
        assert (mount / "é_1.txt").read_bytes() == b"lower accent"
        assert (mount / nested.relative_to(tree) / "file").read_bytes() == b"deep data"
    finally:
        run("fusermount3", "-u", mount)
    info = run("ntfsinfo", "-v", "-F", "/Case", source)
    assert b"Namespace:" in info and b"Win32" in info, info
    run("lowntfs-3g", "-o", "ro,ignore_case", source, mount)
    try:
        assert (mount / "CASE").read_bytes() == b"upper"
        assert (mount / "CASE_1").read_bytes() == b"occupied suffix"
        assert (mount / "CASE_2").read_bytes() == b"lower"
    finally:
        run("fusermount3", "-u", mount)
    reverse = forward.with_name("ntfs-to-ext4")
    restored = directory / "restored.ext4"
    run(reverse, "--verify-data", source, restored)
    info = run("debugfs", "-R", "stat /payload", restored)
    assert f"mtime: 0x{future:08x}:{((fraction << 2) | 1):08x}".encode() in info, info
    assert b"atime: 0xffffffff:00000000" in info, info
    print("Post-2038, pre-1970, subsecond, Unicode, occupied suffix, and long-path fixtures passed", flush=True)


def rename_report_paths(root, forward):
    tree = root / "rename-paths"
    for folder, contents in (("one", b"one"), ("two?", b"two")):
        (tree / folder).mkdir(parents=True)
        (tree / folder / "bad:name").write_bytes(contents)
    (tree / "line\nbreak").write_bytes(b"control")
    (tree / "$MFT").write_bytes(b"user metadata name")
    (tree / "$MFT_1").write_bytes(b"legal name")
    image = root / "rename-paths.img"
    make_ext4(image, tree, 64)
    before = checksum(image)
    preview = run(forward, image)
    assert checksum(image) == before
    expected = (
        b'"one/bad:name" -> "one/bad_name"',
        b'"two?/bad:name" -> "two_/bad_name"',
        b'"line\\nbreak" -> "line_break"',
        b'"$MFT" -> "$MFT_2"',
    )
    for report in (preview, run(forward, image, "--commit", "--verify-data")):
        for line in expected:
            assert line in report, report
        assert b"line\nbreak" not in report
    for name, data in (("/one/bad_name", b"one"), ("/two_/bad_name", b"two"),
                       ("/line_break", b"control"), ("/$MFT_2", b"user metadata name"),
                       ("/$MFT_1", b"legal name")):
        assert run("ntfscat", image, name) == data
    print("Verified unambiguous rename reports and reserved NTFS root names", flush=True)


def posix_metadata_guard(root, forward):
    tree = root / "posix"
    tree.mkdir()
    (tree / "script").write_bytes(b"fixture")
    (tree / "script").chmod(0o750)
    (tree / "acl").write_bytes(b"fixture")
    run("setfacl", "-m", "u:12345:r--", tree / "acl")
    (tree / "capability").write_bytes(b"fixture")
    run("setcap", "cap_net_bind_service=ep", tree / "capability")
    (tree / "owner").write_bytes(b"fixture")
    source = root / "posix.img"
    make_ext4(source, tree, 64, copy_xattrs=True)
    run("debugfs", "-w", "-R", "set_inode_field /owner uid 12345", source)
    before = checksum(source)
    expect_error(forward, source, "--commit", message=b"4 inodes have extended attributes or non-default POSIX")
    assert checksum(source) == before
    run(forward, source, "--commit", "--allow-lossy-metadata")
    assert run("ntfscat", source, "/script") == b"fixture"
    print("Executable modes, attributes, capabilities, and ownership require consent", flush=True)


def mapped_permissions(root, reverse):
    source = root / "mapped.img"
    make_ntfs(source, root / "mapped-format", {"payload": b"data"})
    mapping = root / "UserMapping"
    mapping.write_text("12345:12345:S-1-5-21-314159265-589793238-462643383-1001\n")
    mount = root / "mapped-mount"
    mount.mkdir()
    run("ntfs-3g", "-o", f"permissions,usermapping={mapping}", source, mount)
    try:
        path = mount / "payload"
        os.chown(path, 12345, 12345)
        path.chmod(0o750)
    finally:
        run("fusermount3", "-u", mount)
    target = root / "mapped-out.img"
    run(reverse, "--user-mapping", mapping, source, target)
    info = run("debugfs", "-R", "stat /payload", target)
    assert b"Mode:  0750" in info and b"User: 12345" in info and b"Group: 12345" in info, info
    print("Explicit Windows SID mapping preserved Linux ownership and mode", flush=True)


def ext4_allocation_layouts(root, forward):
    source_tree = root / "allocation-tree"
    source_tree.mkdir()
    contents = bytes(range(256)) * (32768 + 5)
    (source_tree / "payload").write_bytes(contents)
    os.link(source_tree / "payload", source_tree / "alias")
    with (source_tree / "sparse").open("wb") as stream:
        stream.write(b"head")
        stream.seek(2 * 1024**2)
        stream.write(b"tail")

    layouts = (
        ("sparse-zero", "sparse_super2", 0, 0),
        ("sparse-one", "sparse_super2", 1, 0),
        ("sparse-two", "sparse_super2", 2, 0),
        ("bigalloc", "bigalloc", 0, 16 * 1024),
        ("combined", "bigalloc,sparse_super2", 2, 64 * 1024),
    )
    for name, features, backups, cluster_bytes in layouts:
        image = root / f"{name}.img"
        sparse_image(image, 288 if name == "combined" else 192)
        geometry = ("-C", str(cluster_bytes)) if cluster_bytes else ()
        # Keep enough groups for two backups even with 64 KiB allocation units.
        run("mkfs.ext4", "-q", "-b", "4096", "-g", "2048", "-O", features,
            "-E", f"num_backup_sb={backups}", *geometry, "-d", source_tree, image)
        reported = run("dumpe2fs", "-g", image)
        backup_blocks = []
        for row in reported.splitlines():
            cells = row.split(b":")
            if len(cells) == 7 and cells[0].isdigit() and int(cells[0]) and cells[2] != b"-1":
                backup_blocks.append(int(cells[2]))
        if "sparse_super2" in features:
            assert len(backup_blocks) == backups, (name, reported)
        if name == "bigalloc":
            assert backup_blocks, reported
        with image.open("rb") as stream:
            for block in backup_blocks:
                stream.seek(block * 4096 + 0x38)
                assert stream.read(2) == b"\x53\xef"

        before = checksum(image)
        run(forward, image)
        assert checksum(image) == before
        run(forward, image, "--commit", "--verify-data")
        assert run("ntfscat", image, "/payload") == contents
        assert run("ntfscat", image, "/alias") == contents
        assert run("ntfscat", image, "/sparse") == b"head" + bytes(2 * 1024**2 - 4) + b"tail"
        with image.open("rb") as stream:
            for block in backup_blocks:
                stream.seek(block * 4096 + 0x38)
                assert stream.read(2) == bytes(2)
    print("Verified sparse_super2 backup placement and bigalloc allocation maps", flush=True)


def reverse_rejects_truncated_file(root, reverse):
    image = root / "truncation-source.img"
    make_ntfs(image, root / "truncation-source", {"payload": b"complete payload"})
    before = checksum(image)
    hooks = root / "truncation-hooks"
    hooks.mkdir()
    mkfs = hooks / "mkfs.ext4"
    mkfs.write_text("""#!/usr/bin/env python3
import os
import subprocess
import sys

args = sys.argv[1:]
subprocess.run([os.environ["TEST_REAL_MKFS"], *args], check=True)
subprocess.run(["debugfs", "-w", "-R", "set_inode_field /payload size 4", args[-1]],
               check=True)
""")
    mkfs.chmod(0o700)
    env = dict(os.environ, PATH=f"{hooks}:{os.environ['PATH']}",
               TEST_REAL_MKFS=shutil.which("mkfs.ext4"))
    for flags in ((), ("--verify-data",)):
        target = root / "truncated.ext4"
        result = subprocess.run([reverse, *flags, image, target], env=env,
                                capture_output=True, timeout=60)
        assert result.returncode != 0, result.stdout.decode()
        assert b"staged ext4 regular file type or size differs from source" in result.stderr, result.stderr
        assert not target.exists() and checksum(image) == before
    print("Verified the NTFS import rejects truncated files with and without byte verification", flush=True)


def reverse_volume_labels(root, reverse):
    source = root / "labeled-ntfs.img"
    make_ntfs(source, root / "label-fixture", {"payload": b"label test"})
    run("ntfslabel", source, "Résumé")
    target = root / "inherited-label.img"
    run(reverse, source, target)
    assert run("e2label", target).strip() == "Résumé".encode()

    run("ntfslabel", source, "long label over sixteen bytes")
    before = checksum(source)
    target = root / "explicit-label.img"
    expect_error(reverse, source, target, message=b"Supply --label")
    assert not target.exists() and checksum(source) == before
    run(reverse, "--label", "short label", source, target)
    assert run("e2label", target).strip() == b"short label"
    print("Verified NTFS volume label inheritance and explicit override", flush=True)


def reparse_data(tag, body):
    return struct.pack("<IHH", tag, len(body), 0) + body


def hibernation_and_reparse(root, reverse):
    hiber = root / "hibernated.img"
    make_ntfs(hiber, root / "hiber-mount", {"hiberfil.sys": b"HIBR" + bytes(4092)})
    before = checksum(hiber)
    target = root / "hiber-out.img"
    expect_error(reverse, hiber, target, message=b"hibernation or cached metadata")
    assert not target.exists() and checksum(hiber) == before

    interrupted = root / "bad-journal.img"
    make_ntfs(interrupted, root / "journal-mount", {"payload": b"data"})
    logfile = run("ntfsinfo", "-v", "-i", "2", interrupted).decode()
    run_start = re.search(r"^\s+0x0\s+(0x[0-9a-f]+)\s+0x[0-9a-f]+\s*$", logfile, re.M)
    assert run_start, logfile
    with interrupted.open("r+b") as image:
        image.seek(int(run_start.group(1), 16) * 4096)
        image.write(b"RSTR" + bytes(8192 - 4))
    run("ntfsfix", "-n", interrupted)
    before = checksum(interrupted)
    target = root / "bad-journal-out.img"
    expect_error(reverse, interrupted, target, message=b"may require journal recovery")
    assert not target.exists() and checksum(interrupted) == before

    cleared = root / "shutdown.img"
    make_ntfs(cleared, root / "shutdown-mount", {"hiberfil.sys": bytes(4096), "payload": b"data"})
    clean_mount = root / "clean-symlink-mount"
    clean_mount.mkdir()
    run("ntfs-3g", "-o", "special_files=interix", cleared, clean_mount)
    try:
        (clean_mount / "link").symlink_to("payload")
    finally:
        run("fusermount3", "-u", clean_mount)
    clean_out = root / "clean-out.img"
    run(reverse, cleared, clean_out)
    assert b'Fast link dest: "payload"' in run("debugfs", "-R", "stat /link", clean_out)
    for item in ("junction", "placeholder"):
        mount = root / f"{item}-mount"
        image = root / f"{item}.img"
        make_ntfs(image, mount.with_name(f"format-{item}"), {"payload": b"data"})
        mount.mkdir()
        run("ntfs-3g", image, mount)
        try:
            path = mount / item
            if item == "junction":
                path.mkdir()
                subst = r"\??\C:\outside".encode("utf-16-le")
                label = r"C:\outside".encode("utf-16-le")
                body = struct.pack("<HHHH", 0, len(subst), len(subst) + 2, len(label))
                point = reparse_data(0xA0000003, body + subst + b"\x00\x00" + label + b"\x00\x00")
            else:
                path.touch()
                point = reparse_data(0x9000001A, b"\x00" * 8)
            os.setxattr(path, "system.ntfs_reparse_data", point)
        finally:
            run("fusermount3", "-u", mount)
        before = checksum(image)
        target = root / f"{item}-out.img"
        expect_error(reverse, image, target, message=b"unsupported NTFS reparse point")
        assert not target.exists() and checksum(image) == before
    print("Hibernation, damaged journal, clean shutdown, junction, and placeholder fixtures passed", flush=True)


def reject_attached_images(reverse, source, directory):
    loop = run("losetup", "--find", "--show", "--read-only", source).decode().strip()
    try:
        result = directory / "attached-output.img"
        expect_error(reverse, source, result, message=b"source is attached to")
        assert not result.exists()
    finally:
        run("losetup", "-d", loop)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binaries", type=Path, required=True)
    args = parser.parse_args()
    binaries = args.binaries.resolve()
    forward = binaries / "ext4-to-ntfs"
    reverse = binaries / "ntfs-to-ext4"
    with tempfile.TemporaryDirectory(prefix="converter-compatibility-") as tmp:
        root = Path(tmp)
        tree = root / "fixture"
        tree.mkdir()
        (tree / "payload").write_bytes(b"data")
        ext4 = root / "ext4.img"
        make_ext4(ext4, tree, 64)
        ntfs = root / "ntfs.img"
        make_ntfs(ntfs, root / "ntfs-mount", {"payload": b"data"})
        timestamp_and_path(root, forward)
        rename_report_paths(root, forward)
        posix_metadata_guard(root, forward)
        mapped_permissions(root, reverse)
        reverse_volume_labels(root, reverse)
        reverse_rejects_truncated_file(root, reverse)
        ext4_allocation_layouts(root, forward)
        hibernation_and_reparse(root, reverse)
        sync_failures(root, forward, reverse, ext4, ntfs)
        reject_attached_images(reverse, ntfs, root)


if __name__ == "__main__":
    main()
