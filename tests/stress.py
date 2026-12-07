#!/usr/bin/env python3
"""Exercise the release binaries against disposable images on Linux."""

import argparse
import hashlib
import os
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile
import time


def run(*args, **kwargs):
    result = subprocess.run(args, capture_output=True, **kwargs)
    if result.returncode != 0:
        raise RuntimeError(f"{args} exited {result.returncode}\n{result.stderr.decode(errors='replace')}")
    return result.stdout


def expect_error(*args, message):
    result = subprocess.run(args, capture_output=True, timeout=60)
    assert result.returncode != 0 and message in result.stderr, result.stderr.decode()


def checksum(path):
    with path.open("rb") as image:
        return hashlib.file_digest(image, "sha256").hexdigest()


def sparse_image(path, mib):
    with path.open("xb") as image:
        image.truncate(mib * 1024 * 1024)


def make_ext4(path, tree, mib, minimum_inodes=1024, copy_xattrs=False):
    sparse_image(path, mib)
    options = [] if copy_xattrs else ["-E", "no_copy_xattrs"]
    run("mkfs.ext4", "-q", "-b", "4096", "-m", "0", "-N", str(minimum_inodes), *options, "-d", tree, path)


def make_ntfs(path, mount, entries, streams=False):
    sparse_image(path, 64)
    run("mkntfs", "-FQ", path)
    mount.mkdir()
    interface = "windows" if streams else "xattr"
    run("ntfs-3g", "-o", f"streams_interface={interface}", path, mount)
    try:
        for name, data in entries.items():
            (mount / name).write_bytes(data)
    finally:
        run("fusermount3", "-u", mount)


def gate_tool(root, name, pause_after=False):
    gate = root / "gate"
    gate.mkdir()
    hooks = root / "hooks"
    hooks.mkdir()
    original = shutil.which(name)
    wrapper = hooks / name
    # Every concurrent process reports it reached the same point before proceeding.
    pause = 'touch "$CONVERTER_GATE/ready.$$"\n'
    pause += 'while [ ! -e "$CONVERTER_GATE/release" ]; do sleep 0.02; done\n'
    command = f'exec "{original}" "$@"\n'
    if pause_after:
        command = f'"{original}" "$@" || exit $?\n' + pause
        pause = ""
    wrapper.write_text("#!/bin/sh\n" + pause + command)
    wrapper.chmod(0o700)
    env = dict(os.environ, CONVERTER_GATE=str(gate), PATH=f"{hooks}:{os.environ['PATH']}")
    return gate, env


def spawn(*args, env):
    return subprocess.Popen(
        args, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env, start_new_session=True
    )


def stop(children):
    for child in children:
        if child.poll() is None:
            try:
                os.killpg(child.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        child.communicate(timeout=20)


def wait_ready(gate, count, children):
    deadline = time.monotonic() + 45
    while len(list(gate.glob("ready.*"))) < count:
        for child in children:
            if child.poll() is not None:
                out, err = child.communicate()
                raise AssertionError((child.returncode, out, err))
        if time.monotonic() >= deadline:
            raise TimeoutError(f"{count} processes did not reach {gate}")
        time.sleep(0.02)


def race_forward(root, forward, source, workers):
    root.mkdir()
    target = root / "target.img"
    run("cp", "--sparse=always", source, target)
    gate, env = gate_tool(root, "ntfsfix")
    leader = spawn(forward, target, "--commit", env=env)
    challengers = []
    try:
        wait_ready(gate, 1, [leader])
        challengers = [spawn(forward, target, "--commit", env=env) for _ in range(workers - 1)]
        for child in challengers:
            _, err = child.communicate(timeout=20)
            assert child.returncode != 0 and b"could not lock source" in err, err
        assert checksum(target) == checksum(source)
        (gate / "release").touch()
        out, err = leader.communicate(timeout=30)
        assert leader.returncode == 0, (out, err)
        assert run("ntfscat", target, "/payload") == b"fixture contents"
    finally:
        stop([leader, *challengers])


def race_reverse(root, reverse, source, workers):
    root.mkdir()
    target = root / "target.img"
    gate, env = gate_tool(root, "e2fsck", pause_after=True)
    before = checksum(source)
    children = [spawn(reverse, "--size-mib", "32", source, target, env=env) for _ in range(workers)]
    try:
        wait_ready(gate, workers, children)
        assert not target.exists()
        (gate / "release").touch()
        statuses = []
        for child in children:
            _, err = child.communicate(timeout=30)
            statuses.append(child.returncode)
            if child.returncode != 0:
                assert b"File exists" in err, err
        assert statuses.count(0) == 1, statuses
        assert run("debugfs", "-R", "cat /payload", target) == b"fixture contents"
        assert checksum(source) == before
    finally:
        stop(children)


def external_changes(root, forward, reverse, ext4, ntfs):
    root.mkdir()
    for direction in ("forward", "reverse"):
        case = root / direction
        case.mkdir()
        source = case / "source.img"
        is_forward = direction == "forward"
        run("cp", "--sparse=always", ext4 if is_forward else ntfs, source)
        destination = source if is_forward else case / "output.img"
        command = [forward, source, "--commit"] if is_forward else [reverse, source, destination]
        gate, env = gate_tool(case, "ntfsfix" if is_forward else "e2fsck")
        child = spawn(*command, env=env)
        try:
            wait_ready(gate, 1, [child])
            replacement = case / "replacement.img"
            replacement.write_bytes(b"another application replaced the source path")
            replacement.replace(source)
            (gate / "release").touch()
            _, err = child.communicate(timeout=30)
            assert child.returncode != 0 and b"source image changed" in err, err
            assert source.read_bytes() == b"another application replaced the source path"
            if not is_forward:
                assert not destination.exists()
        finally:
            stop([child])
    print("Rejected stale publication after external source replacements", flush=True)


def moved_destination_directory(root, reverse, ntfs):
    root.mkdir()
    destination_dir = root / "destination"
    destination_dir.mkdir()
    destination = destination_dir / "output.img"
    gate, env = gate_tool(root, "e2fsck", pause_after=True)
    child = spawn(reverse, ntfs, destination, env=env)
    before = checksum(ntfs)
    try:
        wait_ready(gate, 1, [child])
        moved = root / "moved"
        destination_dir.rename(moved)
        destination_dir.mkdir()
        staging, = moved.iterdir()
        staging.rename(destination_dir / staging.name)
        (gate / "release").touch()
        _, err = child.communicate(timeout=30)
        assert child.returncode != 0 and b"destination directory changed" in err, err
        assert not destination.exists() and not (moved / destination.name).exists()
        assert checksum(ntfs) == before
    finally:
        stop([child])
    print("Rejected publication after the destination directory was replaced", flush=True)

def interrupted(root, forward, reverse, ext4, ntfs, repeats):
    root.mkdir()
    for index in range(repeats):
        case = root / str(index)
        case.mkdir()
        is_forward = index % 2 == 0
        if is_forward:
            source = case / "forward.img"
            run("cp", "--sparse=always", ext4, source)
            destination = source
            command = [forward, source, "--commit"]
            tool = "ntfsfix"
        else:
            source = ntfs
            destination = case / "reverse.img"
            command = [reverse, source, destination]
            tool = "e2fsck"
        before = checksum(source)
        gate, env = gate_tool(case, tool)
        child = spawn(*command, env=env)
        try:
            wait_ready(gate, 1, [child])
        finally:
            stop([child])
        assert checksum(source) == before
        if is_forward:
            run("e2fsck", "-fn", source)
        else:
            assert not destination.exists()
    print(f"Interrupted {repeats} conversions before publication", flush=True)


def capacity_and_mount_interruption(root, reverse):
    root.mkdir()
    source = root / "capacity.img"
    make_ntfs(source, root / "fixture-mount", {"payload": os.urandom(20 * 1024 * 1024)})
    before = checksum(source)
    target = root / "too-small.img"
    expect_error(reverse, "--size-mib", "16", source, target, message=b"mkfs.ext4 failed")
    assert checksum(source) == before and not target.exists()

    mount_parent = root / "mounts"
    mount_parent.mkdir()
    gate, env = gate_tool(root, "mkfs.ext4")
    env["TMPDIR"] = str(mount_parent)
    target = root / "interrupted.img"
    child = spawn(reverse, source, target, env=env)
    try:
        wait_ready(gate, 1, [child])
    finally:
        stop([child])
        for mount in mount_parent.iterdir():
            if os.path.ismount(mount):
                run("fusermount3", "-u", mount)
    assert checksum(source) == before and not target.exists()
    print("Passed out-of-space and interruption-during-FUSE-read checks", flush=True)


def unsupported_names(root, forward, reverse, ntfs):
    root.mkdir()
    for name, entries, message in (
        ("utf16", {"é" * 200: b"name"}, b"filename exceeds the ext4 limit"),
        ("stream", {"plain": b"data", "plain:stream": b"alternate"}, b"alternate NTFS data streams"),
        ("lost", {"lost+found": b"file"}, b"non-directory named lost+found"),
    ):
        image = root / f"{name}.img"
        make_ntfs(image, root / f"{name}-mount", entries, streams=name == "stream")
        output = root / f"{name}-output.img"
        before = checksum(image)
        expect_error(reverse, image, output, message=message)
        assert not output.exists() and checksum(image) == before

    tree = root / "tree"
    tree.mkdir()
    (tree / "temporary-name").write_bytes(b"name")
    image = root / "invalid.img"
    make_ext4(image, tree, 64)
    # Create raw filename bytes inside ext4 even when the host path is on NTFS.
    run("debugfs", "-w", "-R", b"ln /temporary-name /invalid-\xff", image)
    run("debugfs", "-w", "-R", "unlink /temporary-name", image)
    before = checksum(image)
    expect_error(forward, image, "--commit", message=b"filename that is not valid UTF-8")
    assert checksum(image) == before

    tree = root / "symlinks"
    tree.mkdir()
    (tree / "payload").write_bytes(b"fixture contents")
    (tree / "link").symlink_to("payload")
    image = root / "symlinks.img"
    make_ext4(image, tree, 64)
    before = checksum(image)
    expect_error(forward, image, "--commit", message=b"conversion would omit 1 symlinks")
    assert checksum(image) == before
    run(forward, image, "--commit", "--allow-skipped")
    assert run("ntfscat", image, "/payload") == b"fixture contents"

    bad_ext4 = root / "bad-ext4.img"
    make_ext4(bad_ext4, tree, 64)
    run("debugfs", "-w", "-R", "set_inode_field /payload links_count 5", bad_ext4)
    before = checksum(bad_ext4)
    expect_error(forward, bad_ext4, "--commit", message=b"e2fsck failed")
    assert checksum(bad_ext4) == before

    # Even a dangling destination symlink must survive unchanged.
    symlink = root / "dangling.img"
    symlink.symlink_to("missing.img")
    expect_error(reverse, ntfs, symlink, message=b"destination already exists")
    assert symlink.readlink() == Path("missing.img")
    dirty = root / "dirty.img"
    run("cp", "--sparse=always", ntfs, dirty)
    run("ntfsfix", dirty)
    before = checksum(dirty)
    dirty_output = root / "dirty-output.img"
    expect_error(reverse, dirty, dirty_output, message=b"NTFS volume is dirty")
    assert not dirty_output.exists() and checksum(dirty) == before

    result = root / "case-and-colon.img"
    run(reverse, ntfs, result)
    for entry, expected in (("Case", b"1"), ("case", b"2"), ("a:b", b"colon")):
        assert run("debugfs", "-R", f"cat /{entry}", result) == expected


def peak_round_trip(root, forward, reverse, count):
    root.mkdir()
    tree = root / "tree"
    tree.mkdir()
    # Fan-out stresses large B-tree indexes and verified lookups.
    bulk = tree / "bulk"
    bulk.mkdir()
    for start in range(0, count, 25000):
        batch = bulk / f"{start:07}"
        batch.mkdir()
        for index in range(start, min(start + 25000, count)):
            (batch / f"entry-{index:07}").write_bytes(index.to_bytes(8, "little"))

    names = {
        "Case": "Case", "case": "case_1", "a?": "a__1", "a_": "a_",
        "COM¹.txt": "_COM¹.txt", "NUL .ext": "_NUL .ext", "CONIN$": "_CONIN$",
        "trailing. ": "trailing", "$MFT": "$MFT_1", "x" * 255: "x" * 255,
        "é" * 127: "é" * 127, "🎵" * 63: "🎵" * 63,
    }
    for original in names:
        (tree / original).write_bytes(original.encode())
    long_dir = tree / ("d" * 255)
    long_dir.mkdir()
    for index in range(40):
        (long_dir / (f"{index:02}" + "n" * 253)).write_bytes(bytes([index]) * 512)

    base = tree / "link-root"
    base.write_bytes(b"same inode")
    for index in range(1023):
        os.link(base, tree / f"hard-{index:04}")
    # More than 2 GiB logical size and many alternating sparse/data extents.
    sparse = tree / "sparse"
    with sparse.open("wb") as handle:
        for index in range(768):
            handle.seek(index * 8192)
            handle.write(index.to_bytes(8, "little") + b"x" * 4088)
        handle.seek(3 * 1024**3)
        handle.write(b"end")
    expected_sparse = checksum(sparse)

    source = root / "source.img"
    result = root / "result.img"
    mib = max(192, (count * 8 * 1024) // (1024**2) + 96)
    make_ext4(source, tree, mib, count + 2048)
    before = checksum(source)
    run(forward, source)
    assert checksum(source) == before
    started = time.monotonic()
    forward_log = run(forward, source, "--commit")
    assert b"Hard links preserved:    1023" in forward_log, forward_log
    assert b"Checking filesystem consistency" in run("ntfsresize", "--info", "--no-action", "--no-progress-bar", source)
    print(f"Forward peak image converted in {time.monotonic() - started:.2f}s", flush=True)
    before = checksum(source)
    started = time.monotonic()
    run(reverse, source, result)
    print(f"Reverse peak image converted in {time.monotonic() - started:.2f}s", flush=True)
    assert checksum(source) == before

    dump = root / "dump"
    dump.mkdir()
    # Dump just the large directory once, then check every entry and its bytes.
    run("debugfs", "-R", f"rdump /bulk {dump}", result)
    files = list((dump / "bulk").glob("*/entry-*"))
    assert len(files) == count, (len(files), count)
    for path in files:
        assert path.read_bytes() == int(path.name.removeprefix("entry-")).to_bytes(8, "little")
    for original, destination in names.items():
        assert run("debugfs", "-R", f'cat "/{destination}"', result) == original.encode(), destination
    for index in (0, 7, 39):
        path = f"/{long_dir.name}/{index:02}" + "n" * 253
        assert run("debugfs", "-R", f"cat {path}", result) == bytes([index]) * 512
    link = run("debugfs", "-R", "stat /link-root", result).split(b"\n")
    alias = run("debugfs", "-R", "stat /hard-1022", result).split(b"\n")
    assert link[0] == alias[0] and any(b"Links: 1024" in line for line in link), (link, alias)
    extracted_sparse = root / "extracted-sparse"
    run("debugfs", "-R", f"dump /sparse {extracted_sparse}", result)
    assert checksum(extracted_sparse) == expected_sparse
    print(f"Verified {count:,} directory entries, 1,024 names for one inode, and a 3 GiB sparse file", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binaries", type=Path, required=True)
    parser.add_argument("--work-dir", type=Path)
    parser.add_argument("--workers", type=int, default=8)
    parser.add_argument("--rounds", type=int, default=2)
    parser.add_argument("--interruptions", type=int, default=6)
    parser.add_argument("--files", type=int, default=12000, help="peak fixture entry count, or 0 to skip")
    args = parser.parse_args()
    assert args.workers >= 2 and args.rounds >= 1 and args.interruptions >= 2 and args.files >= 0
    binaries = args.binaries.resolve()
    forward = binaries / "ext4-to-ntfs"
    reverse = binaries / "ntfs-to-ext4"

    with tempfile.TemporaryDirectory(prefix="filesystem-stress-", dir=args.work_dir) as tmp:
        root = Path(tmp)
        tree = root / "fixture"
        tree.mkdir()
        (tree / "payload").write_bytes(b"fixture contents")
        ext4 = root / "forward.img"
        make_ext4(ext4, tree, 64)
        ntfs = root / "reverse.img"
        make_ntfs(ntfs, root / "fixture-mount", {"payload": b"fixture contents", "Case": b"1", "case": b"2", "a:b": b"colon"})
        for round_number in range(args.rounds):
            race_forward(root / f"forward-race-{round_number}", forward, ext4, args.workers)
            race_reverse(root / f"reverse-race-{round_number}", reverse, ntfs, args.workers)
        print(f"Passed {args.rounds} races in each direction with {args.workers} processes per race", flush=True)
        external_changes(root / "external-changes", forward, reverse, ext4, ntfs)
        moved_destination_directory(root / "moved-destination", reverse, ntfs)
        interrupted(root / "interruptions", forward, reverse, ext4, ntfs, args.interruptions)
        unsupported_names(root / "edge-cases", forward, reverse, ntfs)
        capacity_and_mount_interruption(root / "capacity", reverse)
        if args.files:
            peak_round_trip(root / "peak", forward, reverse, args.files)


if __name__ == "__main__":
    main()
