#!/usr/bin/env python3
"""Verify GUI free-block backend, force-unmount and automatic NTFS tail prep."""
import argparse
import os
import subprocess
import tempfile
from pathlib import Path
from partition_streams import fixture
from partition_fixture import run


def invoke(binary, action, device, uuid, fast=False):
    flags = ["--free-block", "--auto-prepare", "--force-unmount", "--allow-data-rewrite"]
    if fast: flags.append("--skip-content-verification")
    return subprocess.run([binary,"--worker",action,device,uuid,"ntfs","ext4","yes",*flags],capture_output=True,timeout=180)


def volume_bytes(device):
    with device.open("rb") as file: boot=file.read(512)
    return (int.from_bytes(boot[40:48],"little")+1)*int.from_bytes(boot[11:13],"little")


def exercise(root,binary):
    for fast in (False,True):
        case=root/str(fast);case.mkdir()
        mount=case/"mount";mount.mkdir()
        with fixture(case) as (disk,device):
            run("mkntfs","-FQq",device)
            run("ntfs-3g","-o","streams_interface=xattr",device,mount)
            expected={"large":bytes(range(256))*32768,"resident":b"resident data survives auto preparation"}
            try:
                for name,data in expected.items(): (mount/name).write_bytes(data)
                os.link(mount/"large",mount/"alias")
                uuid=run("lsblk","-ndo","PARTUUID",device).decode().strip()
                table=run("sfdisk","--dump",disk)
                old_size=volume_bytes(device)
                bad=invoke(binary,"check",device,"wrong-uuid",fast)
                assert bad.returncode and b"identity changed" in bad.stderr,bad.stderr
                assert os.path.ismount(mount),"stale identity unmounted a different selection"
                with (mount/"large").open("rb"):
                    busy=invoke(binary,"check",device,uuid,fast)
                    assert busy.returncode and os.path.ismount(mount),"busy filesystem was detached"
                    assert volume_bytes(device)==old_size
                checked=invoke(binary,"check",device,uuid,fast)
                assert checked.returncode==0,checked.stderr.decode()
                assert not os.path.ismount(mount),checked.stdout
                assert volume_bytes(device)==old_size,"preflight resized NTFS"
                assert b"will shrink NTFS" in checked.stdout,checked.stdout
                result=invoke(binary,"convert",device,uuid,fast)
                assert result.returncode==0,(result.stdout.decode()[-2000:],result.stderr.decode())
                assert b"Preparing recovery tail" in result.stdout
                run("e2fsck","-fn",device)
                assert run("sfdisk","--dump",disk)==table
                run("mount","-t","ext4","-o","ro",device,mount)
                for name,data in expected.items(): assert (mount/name).read_bytes()==data,name
                assert (mount/"alias").stat().st_ino==(mount/"large").stat().st_ino
                print(f"GUI free-block fast={fast}: stale UUID, forced unmount, read-only resize preflight, automatic tail, bytes, hardlink, GPT and fsck passed",flush=True)
            finally:
                if os.path.ismount(mount): run("umount",mount)

if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__);parser.add_argument("binary",type=Path);args=parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="fsconverter-gui-freeblock-") as directory:
        exercise(Path(directory),args.binary.resolve())
