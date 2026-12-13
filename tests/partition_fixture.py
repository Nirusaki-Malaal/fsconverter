"""Create disposable GPT partitions for integration tests."""

import hashlib
import subprocess
import time
from contextlib import contextmanager
from pathlib import Path


def run(*args, **kwargs):
    result = subprocess.run(args, capture_output=True, **kwargs)
    if result.returncode != 0:
        raise RuntimeError(f"{args} exited {result.returncode}\n{result.stdout.decode(errors='replace')[-8000:]}\n{result.stderr.decode(errors='replace')}")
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


def make_ntfs(path, mount, entries, streams=False, mib=64):
    sparse_image(path, mib)
    run("mkntfs", "-FQ", path)
    mount.mkdir()
    interface = "windows" if streams else "xattr"
    run("ntfs-3g", "-o", f"streams_interface={interface}", path, mount)
    try:
        for name, data in entries.items():
            (mount / name).write_bytes(data)
    finally:
        run("fusermount3", "-u", mount)


@contextmanager
def partition(root, sector_size, partition_mib=128, start_sector=None):
    image = root / "disk.img"
    sparse_image(image, partition_mib + 16)
    loop = Path(run(
        "losetup", "--find", "--show", "--partscan", "--sector-size", str(sector_size), image,
    ).decode().strip())
    try:
        start = 1024 * 1024 // sector_size if start_sector is None else start_sector
        length = partition_mib * 1024**2 // sector_size
        run("sfdisk", loop, input=f"label: gpt\nstart={start}, size={length}, type=linux\n".encode())
        device = Path(f"{loop}p1")
        deadline = time.monotonic() + 10
        while not device.is_block_device() and time.monotonic() < deadline:
            time.sleep(0.05)
        assert device.is_block_device(), f"missing loop partition {device}"
        yield image, device
    finally:
        run("losetup", "--detach", loop)
